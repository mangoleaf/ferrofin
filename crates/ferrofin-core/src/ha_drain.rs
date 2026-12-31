//! The HA drain's durable half: handing this pod's transcode ownership off.
//!
//! `SIGTERM` begins a drain (`docs/investigations/postgres-ha-state-design.md`,
//! section 7.5): the role becomes `Draining` (readiness fails), new sessions and
//! transcodes are refused, scheduled tasks, scans, recordings and transcodes
//! stop starting, and the work this pod owns is finished or handed off before
//! axum drains in-flight requests.
//!
//! This module is the handoff of `FerrofinTranscodeJobs` ownership (section
//! 4.10, HA-11): for every job row this pod owns it commits the resume cursor
//! (`State = 'handoff'`, `CompletedSegment`) **while still the owner**, and only
//! then releases the lease. The order is the invariant: a successor that finds
//! the row after the release always finds the cursor the old owner committed,
//! so it resumes at `CompletedSegment + 1` and never rewrites a segment number.
//!
//! The local transcode runtime stops its ffmpeg after this returns; the kill
//! itself is the HLS manager's (`HlsStreamManager::shutdown`). On SQLite (and
//! with no owned rows) every call here is a no-op.

use ferrofin_db::Database;
use ferrofin_db::cluster_transcodes;
use ferrofin_traits::error::ServiceError;

/// How long a handed-off row's lease stays valid for the successor to read it.
///
/// The transcode-ownership design gives jobs a 10 s TTL (shorter than the
/// generic 60 s lease, because the client-visible failover gap is bounded by
/// it): long enough for another pod to acquire the row, short enough that a
/// pod which dies mid-handoff is recovered quickly.
pub const TRANSCODE_HANDOFF_TTL_MS: i64 = 10_000;

/// What one drain's handoff did, per owned row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HandoffSummary {
    /// Rows whose handoff cursor was committed and whose lease was released.
    pub handed_off: u64,
    /// Rows released without a handoff (they were already terminal).
    pub released: u64,
    /// Rows this pod no longer owned (the fence was lost); left alone.
    pub lost: u64,
    /// Rows whose cursor committed but whose release matched nothing.
    pub unreleased: u64,
}

impl HandoffSummary {
    /// Whether every owned row was handed off or released.
    #[must_use]
    pub fn is_clean(self) -> bool {
        self.lost == 0 && self.unreleased == 0
    }
}

/// Hands this pod's owned transcode jobs to whichever pod takes over next.
#[derive(Debug)]
pub struct DrainCoordinator {
    db: Database,
    owner: String,
}

impl DrainCoordinator {
    /// A coordinator for `owner` (the same instance id the transcode runtime
    /// writes into `FerrofinTranscodeJobs.OwnerInstanceId`).
    #[must_use]
    pub fn new(db: Database, owner: impl Into<String>) -> Self {
        Self {
            db,
            owner: owner.into(),
        }
    }

    /// The pod id whose rows this hands off.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Commits the handoff cursor of every owned transcode job, then releases
    /// its lease (HA-11).
    ///
    /// A terminal row (`finished`/`failed`) is only released: rewriting it to
    /// `handoff` would resurrect a job that ended. A row whose fence was lost
    /// (another pod took it after expiry) is left untouched - its new owner's
    /// writes are not ours to make.
    ///
    /// # Errors
    /// A database error. A drain treats that as "hand off what we can, then
    /// exit": the lease expiry recovers the rest.
    #[allow(clippy::too_many_lines)]
    pub async fn hand_off_transcodes(&self, ttl_ms: i64) -> Result<HandoffSummary, ServiceError> {
        // Read the owned rows on the reader pool, then hand each off in its own
        // short row-locked transaction on the dedicated coordination pool. The
        // row lock (`by_id_for_update`) + output lock serialise it with a
        // heartbeat: the heartbeat waits while handoff commits, then its fenced
        // update sees `handoff`/unowned and touches nothing. No database-wide
        // writer lock is taken, so a long scan or migration cannot block a
        // drain or the heartbeats it races.
        let jobs = {
            let mut connection = self
                .db
                .pool()
                .acquire()
                .await
                .map_err(|err| ServiceError::backend(format!("drain database: {err}")))?;
            cluster_transcodes::owned(&mut connection, &self.owner)
                .await
                .map_err(|err| ServiceError::backend(format!("drain transcode rows: {err}")))?
        };
        let mut summary = HandoffSummary::default();
        for job in jobs {
            let mut transaction = self
                .db
                .begin_coordination_write()
                .await
                .map_err(|err| ServiceError::backend(format!("drain database: {err}")))?;
            cluster_transcodes::lock_output(&mut transaction, &job.output_id)
                .await
                .map_err(|err| ServiceError::backend(format!("drain output lock: {err}")))?;
            let row = cluster_transcodes::by_id_for_update(&mut transaction, &job.output_id)
                .await
                .map_err(|err| ServiceError::backend(format!("drain transcode row: {err}")))?;
            let Some(row) = row.filter(|row| {
                row.owner_instance_id.as_deref() == Some(self.owner.as_str())
                    && row.fencing_token == job.fencing_token
            }) else {
                summary.lost += 1;
                transaction
                    .rollback()
                    .await
                    .map_err(|err| ServiceError::backend(format!("drain rollback: {err}")))?;
                continue;
            };
            if matches!(row.state.as_str(), "finished" | "failed") {
                if cluster_transcodes::release(
                    &mut transaction,
                    &row.output_id,
                    &self.owner,
                    row.fencing_token,
                )
                .await
                .map_err(|err| ServiceError::backend(format!("drain release: {err}")))?
                {
                    summary.released += 1;
                } else {
                    summary.lost += 1;
                }
                transaction
                    .commit()
                    .await
                    .map_err(|err| ServiceError::backend(format!("drain commit: {err}")))?;
                continue;
            }
            // The cursor first, still owned: this is the handoff commit. Its
            // value is the row's cursor under the row lock, not the snapshot's.
            let committed = cluster_transcodes::handoff(
                &mut transaction,
                &row.output_id,
                &self.owner,
                row.fencing_token,
                row.completed_segment,
                ttl_ms,
            )
            .await
            .map_err(|err| ServiceError::backend(format!("drain handoff: {err}")))?;
            if !committed {
                summary.lost += 1;
                tracing::warn!(
                    output_id = %row.output_id,
                    owner = %self.owner,
                    "transcode lease was lost before the drain could hand it off"
                );
                transaction
                    .commit()
                    .await
                    .map_err(|err| ServiceError::backend(format!("drain commit: {err}")))?;
                continue;
            }
            summary.handed_off += 1;
            // Only now, with the resume boundary durable, release the row.
            if cluster_transcodes::release(
                &mut transaction,
                &row.output_id,
                &self.owner,
                row.fencing_token,
            )
            .await
            .map_err(|err| ServiceError::backend(format!("drain release: {err}")))?
            {
                summary.released += 1;
            } else {
                summary.unreleased += 1;
                tracing::warn!(
                    output_id = %row.output_id,
                    owner = %self.owner,
                    "transcode handoff committed but its lease was not released"
                );
            }
            transaction
                .commit()
                .await
                .map_err(|err| ServiceError::backend(format!("drain commit: {err}")))?;
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use ferrofin_db::cluster_transcodes::{self, TranscodeJob};
    use ferrofin_db::test_support::test_db;

    use super::{DrainCoordinator, HandoffSummary, TRANSCODE_HANDOFF_TTL_MS};

    async fn own(db: &ferrofin_db::Database, output_id: &str, owner: &str, segment: i64) -> i64 {
        let mut connection = db.writer().acquire().await.expect("writer");
        let token = cluster_transcodes::acquire(
            &mut connection,
            &TranscodeJob {
                output_id: output_id.to_owned(),
                staging_dir: format!("/staging/{output_id}"),
                playlist_path: format!("/hls/{output_id}.m3u8"),
                ..TranscodeJob::default()
            },
            owner,
            60_000,
        )
        .await
        .expect("acquire")
        .expect("unowned row is acquirable")
        .fence;
        assert!(
            cluster_transcodes::heartbeat(
                &mut connection,
                output_id,
                owner,
                token,
                Some(segment),
                60_000
            )
            .await
            .expect("heartbeat"),
            "the owner commits its last segment"
        );
        token
    }

    /// The handoff cursor is committed before the lease is released, and the
    /// successor resumes from it with a higher fence.
    #[tokio::test]
    async fn drain_commits_the_handoff_cursor_then_releases() {
        let db = test_db().await;
        let token = own(&db, "drain-1", "pod-a", 5).await;

        let summary = DrainCoordinator::new(db.clone(), "pod-a")
            .hand_off_transcodes(TRANSCODE_HANDOFF_TTL_MS)
            .await
            .expect("drain");
        assert_eq!(
            summary,
            HandoffSummary {
                handed_off: 1,
                released: 1,
                ..HandoffSummary::default()
            }
        );
        assert!(summary.is_clean());

        let mut connection = db.writer().acquire().await.expect("writer");
        let row = cluster_transcodes::by_id(&mut connection, "drain-1")
            .await
            .expect("read")
            .expect("row");
        // A release that ran first would have cleared the owner, so the handoff
        // would have matched nothing and left `running`: this state proves the
        // cursor was committed while the row was still owned.
        assert_eq!(row.state, "handoff");
        assert_eq!(row.completed_segment, 5);
        assert_eq!(row.owner_instance_id, None);

        let second = cluster_transcodes::acquire(
            &mut connection,
            &TranscodeJob {
                output_id: "drain-1".to_owned(),
                staging_dir: "/staging/drain-1".to_owned(),
                playlist_path: "/hls/drain-1.m3u8".to_owned(),
                ..TranscodeJob::default()
            },
            "pod-b",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("pod B takes over at once")
        .fence;
        assert!(second > token, "the fence only grows");
        assert!(
            !cluster_transcodes::heartbeat(
                &mut connection,
                "drain-1",
                "pod-a",
                token,
                Some(6),
                60_000
            )
            .await
            .expect("stale heartbeat"),
            "the draining pod cannot publish past its handoff"
        );
    }

    /// A heartbeat racing the drain cannot move a handed-off row back to
    /// running, and the handoff+release transaction leaves the final state
    /// `handoff` with no owner.
    #[tokio::test]
    async fn concurrent_heartbeats_do_not_overwrite_a_handoff() {
        let db = test_db().await;
        let token = own(&db, "drain-race", "pod-a", 4).await;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let beat_stop = std::sync::Arc::clone(&stop);
        let beat_db = db.clone();
        let heartbeat = tokio::spawn(async move {
            let mut segment = 5;
            while !beat_stop.load(std::sync::atomic::Ordering::Acquire) {
                let mut connection = beat_db.writer().acquire().await.expect("writer");
                let _ = cluster_transcodes::publish_segment(
                    &mut connection,
                    "drain-race",
                    "pod-a",
                    token,
                    segment,
                    60_000,
                )
                .await;
                drop(connection);
                segment += 1;
                tokio::task::yield_now().await;
            }
        });
        let summary = DrainCoordinator::new(db.clone(), "pod-a")
            .hand_off_transcodes(TRANSCODE_HANDOFF_TTL_MS)
            .await
            .expect("drain");
        stop.store(true, std::sync::atomic::Ordering::Release);
        heartbeat.await.expect("heartbeat task");
        assert_eq!(summary.handed_off, 1);
        assert_eq!(summary.released, 1);
        let mut connection = db.writer().acquire().await.expect("writer");
        let row = cluster_transcodes::by_id(&mut connection, "drain-race")
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.state, "handoff");
        assert_eq!(row.owner_instance_id, None);
    }

    /// A pod whose lease already expired hands off nothing: the handoff is
    /// fenced on the unexpired lease, and the row is left for whoever takes it.    /// A pod whose lease already expired hands off nothing: the handoff is
    /// fenced on the unexpired lease, and the row is left for whoever takes it.
    #[tokio::test]
    async fn drain_leaves_a_row_whose_lease_expired() {
        let db = test_db().await;
        own(&db, "drain-2", "pod-a", 2).await;
        let mut connection = db.writer().acquire().await.expect("writer");
        assert_eq!(
            cluster_transcodes::expire_lease(&mut connection, "drain-2")
                .await
                .expect("expire"),
            1
        );
        drop(connection);

        let summary = DrainCoordinator::new(db.clone(), "pod-a")
            .hand_off_transcodes(TRANSCODE_HANDOFF_TTL_MS)
            .await
            .expect("drain");
        assert_eq!(
            summary,
            HandoffSummary {
                lost: 1,
                ..HandoffSummary::default()
            }
        );
        let mut connection = db.writer().acquire().await.expect("writer");
        let row = cluster_transcodes::by_id(&mut connection, "drain-2")
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));
        assert_eq!(row.state, "running");
    }

    /// A terminal row is released, never rewritten to `handoff`.
    #[tokio::test]
    async fn drain_releases_a_terminal_row_without_resurrecting_it() {
        let db = test_db().await;
        let token = own(&db, "drain-3", "pod-a", 4).await;
        let mut connection = db.writer().acquire().await.expect("writer");
        assert!(
            cluster_transcodes::finish(
                &mut connection,
                "drain-3",
                "pod-a",
                token,
                "finished",
                None
            )
            .await
            .expect("finish")
        );
        drop(connection);

        let summary = DrainCoordinator::new(db.clone(), "pod-a")
            .hand_off_transcodes(TRANSCODE_HANDOFF_TTL_MS)
            .await
            .expect("drain");
        assert_eq!(
            summary,
            HandoffSummary {
                released: 1,
                ..HandoffSummary::default()
            }
        );
        let mut connection = db.writer().acquire().await.expect("writer");
        let row = cluster_transcodes::by_id(&mut connection, "drain-3")
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.state, "finished");
        assert_eq!(row.owner_instance_id, None);
    }

    // ---- HA-11: two processes, one draining ----

    #[cfg(unix)]
    const POD_MODE: &str = "FERROFIN_HA_DRAIN_POD";

    #[cfg(unix)]
    const JOBS: [(&str, i64); 2] = [("ha-11-out-1", 3), ("ha-11-out-2", 7)];

    #[cfg(unix)]
    fn test_name() -> String {
        let module = module_path!();
        format!(
            "{}::ha_11_sigterm_hands_off_a_transcode_before_releasing_its_lease",
            module.split_once("::").map_or(module, |(_, rest)| rest)
        )
    }

    #[cfg(unix)]
    async fn connect_pod_db() -> ferrofin_db::Database {
        let mut settings = ferrofin_db::postgres::PostgresSettings {
            host: std::env::var("FERROFIN_HA_HOST").expect("pod host"),
            port: Some(
                std::env::var("FERROFIN_HA_PORT")
                    .expect("pod port")
                    .parse()
                    .expect("port"),
            ),
            user: std::env::var("FERROFIN_HA_USER").expect("pod user"),
            name: std::env::var("FERROFIN_HA_DB").expect("pod database"),
            password: None,
            ssl_mode: None,
            ssl_root_cert: None,
        };
        let password = std::env::var("FERROFIN_HA_PASS").unwrap_or_default();
        if !password.is_empty() {
            settings.password = Some(ferrofin_model::secret::Secret::new(password));
        }
        ferrofin_db::Database::connect_postgres(&settings, Some(2), Some(128))
            .await
            .expect("pod database")
    }

    #[cfg(unix)]
    async fn run_pod() {
        let db = connect_pod_db().await;
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        let mut connection = db.writer().acquire().await.expect("writer");
        for (output_id, segment) in JOBS {
            let token = cluster_transcodes::acquire(
                &mut connection,
                &TranscodeJob {
                    output_id: output_id.to_owned(),
                    staging_dir: format!("/staging/{output_id}"),
                    playlist_path: format!("/hls/{output_id}.m3u8"),
                    ..TranscodeJob::default()
                },
                "pod-a",
                60_000,
            )
            .await
            .expect("acquire")
            .expect("pod A owns the job")
            .fence;
            assert!(
                cluster_transcodes::heartbeat(
                    &mut connection,
                    output_id,
                    "pod-a",
                    token,
                    Some(segment),
                    60_000
                )
                .await
                .expect("heartbeat"),
                "pod A commits its last segment"
            );
        }
        drop(connection);

        terminate.recv().await;
        let summary = DrainCoordinator::new(db, "pod-a")
            .hand_off_transcodes(TRANSCODE_HANDOFF_TTL_MS)
            .await
            .expect("pod A drains");
        assert_eq!(summary.handed_off, 2, "{summary:?}");
        assert_eq!(summary.released, 2, "{summary:?}");
    }

    /// Kills and reaps the pod A child on every exit path.
    #[cfg(unix)]
    struct PodGuard(Option<std::process::Child>);

    #[cfg(unix)]
    impl PodGuard {
        fn id(&self) -> u32 {
            self.0.as_ref().expect("child running").id()
        }

        fn wait(&mut self) -> std::process::ExitStatus {
            self.0
                .take()
                .expect("child running")
                .wait()
                .expect("reap pod A")
        }
    }

    #[cfg(unix)]
    impl Drop for PodGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[cfg(unix)]
    async fn wait_for_rows(
        db: &ferrofin_db::Database,
        what: &str,
        wanted: fn(&TranscodeJob) -> bool,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let mut connection = db.writer().acquire().await.expect("acquire");
                let mut all = true;
                for (output_id, _) in JOBS {
                    match cluster_transcodes::by_id(&mut connection, output_id).await {
                        Ok(Some(row)) if wanted(&row) => {}
                        _ => all = false,
                    }
                }
                drop(connection);
                if all {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the rows never reached: {what}"));
    }

    /// `HA-11`: SIGTERM drains pod A - the handoff cursor is committed before
    /// its lease is released - and pod B takes its transcodes over, resuming at
    /// the committed segment with a higher fence.
    #[cfg(unix)]
    #[tokio::test]
    async fn ha_11_sigterm_hands_off_a_transcode_before_releasing_its_lease() {
        use ferrofin_db::test_support::postgres::TestServer;

        if std::env::var(POD_MODE).is_ok() {
            run_pod().await;
            return;
        }
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db = test.open().await;
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("the test binary"));
        command
            .arg("--exact")
            .arg(test_name())
            .arg("--nocapture")
            .env(POD_MODE, "drain")
            .env("FERROFIN_HA_HOST", &test.settings.host)
            .env(
                "FERROFIN_HA_PORT",
                test.settings.port.unwrap_or(5432).to_string(),
            )
            .env("FERROFIN_HA_USER", &test.settings.user)
            .env("FERROFIN_HA_DB", &test.settings.name)
            .env(
                "FERROFIN_HA_PASS",
                test.settings
                    .password
                    .as_ref()
                    .map_or("", ferrofin_model::secret::Secret::expose),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut pod = PodGuard(Some(command.spawn().expect("spawn pod A")));
        wait_for_rows(&db, "pod A owning the jobs", |row| {
            row.owner_instance_id.as_deref() == Some("pod-a")
                && row.state == "running"
                && row.completed_segment >= 0
        })
        .await;
        let status = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pod.id().to_string())
            .status()
            .expect("send SIGTERM");
        assert!(status.success(), "kill -TERM failed");
        wait_for_rows(&db, "the handoff committed and the lease released", |row| {
            row.state == "handoff" && row.owner_instance_id.is_none()
        })
        .await;
        let exit = pod.wait();
        assert!(exit.success(), "pod A exited with {exit}");

        let mut connection = db.writer().acquire().await.expect("writer");
        for (output_id, segment) in JOBS {
            let row = cluster_transcodes::by_id(&mut connection, output_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.completed_segment, segment);
            let token = cluster_transcodes::acquire(
                &mut connection,
                &TranscodeJob {
                    output_id: output_id.to_owned(),
                    staging_dir: format!("/staging/{output_id}"),
                    playlist_path: format!("/hls/{output_id}.m3u8"),
                    ..TranscodeJob::default()
                },
                "pod-b",
                60_000,
            )
            .await
            .expect("acquire")
            .expect("pod B takes the job over")
            .fence;
            assert!(token > row.fencing_token, "the fence only grows");
            let row = cluster_transcodes::by_id(&mut connection, output_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(
                row.completed_segment, segment,
                "pod B resumes at the cursor"
            );
            assert_eq!(
                row.run_start_segment,
                segment + 1,
                "the successor resumes at HandoffSegment + 1"
            );
            assert_eq!(row.owner_instance_id.as_deref(), Some("pod-b"));
        }
    }
}
