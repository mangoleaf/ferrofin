//! Fence-aware transcode cleanup for the HA cluster (DT-08, design 8.5).
//!
//! The sweep runs under the `sweep:transcodes` lease so two pods never reap
//! the same generation. It reads every job row on the database clock first:
//! a live row's current generation (and anything at or above its fence) is
//! never deleted, a sealed older generation past the client window is pruned,
//! a terminal row past retention loses its output tree and then its row, and
//! stale `.tmp` files are removed. If the database cannot be read nothing is
//! deleted.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use ferrofin_db::Database;
use ferrofin_db::cluster_transcodes::{self, TranscodeJob};
use ferrofin_traits::error::ServiceError;

use crate::ha_leases::HeldLease;

/// How long a terminal row's output tree is kept before the sweep reaps it
/// (design O-12: 24 h).
pub const GENERATION_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// How long a `.tmp` file may sit in a generation before it belongs to a dead
/// ffmpeg (the job lease plus a segment's slack).
pub const TRANSCODE_TEMP_RETENTION_MS: i64 = 60_000;

/// How long a sealed older generation stays available so a client's old
/// playlist can still fetch its segments after a takeover (the client window
/// plus margin; design 8.5 step 2).
pub const OLD_GENERATION_RETENTION_MS: i64 = 10 * 60 * 1000;

/// How long stale per-pod activity rows are kept before pruning.
pub const ACTIVITY_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// What one fence-aware cleanup pass did (DT-08).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepSummary {
    /// Old generation directories removed from live outputs.
    pub generations_pruned: usize,
    /// Output trees removed whole (terminal rows past retention, or no row).
    pub outputs_reaped: usize,
    /// Generation directories inside those trees.
    pub generations_reaped: usize,
    /// Terminal rows deleted after their tree went.
    pub rows_deleted: u64,
    /// Stale `.tmp` files removed.
    pub temp_files_removed: usize,
    /// Stale activity rows removed.
    pub activity_rows_removed: u64,
}

/// Takes the `sweep:transcodes` lease and runs the fence-aware transcode
/// cleanup (DT-08, design section 8.5): `None` when another pod holds the
/// sweep. The lease is renewed while the tree is walked so a large share
/// cannot outlive it and let a second pod sweep the same generations.
///
/// # Errors
/// A database error: with the database unreachable nothing is deleted.
pub async fn sweep_transcodes(
    db: &Database,
    root: &Path,
    retention_ms: i64,
) -> Result<Option<SweepSummary>, ServiceError> {
    let Some(mut lease) =
        HeldLease::acquire(db, "sweep:transcodes", &crate::ha_leases::instance_id()).await?
    else {
        return Ok(None);
    };
    lease.start_renewal();
    let swept = sweep_generations(db, root, retention_ms).await;
    lease.release().await;
    swept.map(Some)
}

/// The cleanup itself, for a caller that already holds `sweep:transcodes`.
///
/// Fence-aware: a row's current generation is never removed, nor is anything
/// at or above its fence. A live row only loses sealed older generations once
/// they are past [`OLD_GENERATION_RETENTION_MS`]; a terminal row past
/// `retention_ms` loses its whole output directory and then its row; `.tmp`
/// files older than [`TRANSCODE_TEMP_RETENTION_MS`] are swept in every
/// generation. An output directory no row names is removed once untouched for
/// the retention. Nothing is deleted when the database cannot be read.
///
/// # Errors
/// A database error: with the database unreachable nothing is deleted.
pub async fn sweep_generations(
    db: &Database,
    root: &Path,
    retention_ms: i64,
) -> Result<SweepSummary, ServiceError> {
    let mut connection = db
        .writer()
        .acquire()
        .await
        .map_err(|err| ServiceError::backend(format!("transcode sweep: {err}")))?;
    let now = cluster_transcodes::db_now_ms(&mut connection)
        .await
        .map_err(|err| ServiceError::backend(format!("transcode sweep: {err}")))?;
    let rows = cluster_transcodes::all(&mut connection)
        .await
        .map_err(|err| ServiceError::backend(format!("transcode sweep: {err}")))?;

    let mut summary = SweepSummary::default();
    let mut named = std::collections::HashSet::new();
    for row in &rows {
        named.insert(row.output_id.clone());
        let last_updated = row.updated_at_ms.max(row.heartbeat_at_ms);
        let terminal = matches!(row.state.as_str(), "finished" | "failed")
            && row.owner_instance_id.is_none()
            && row.lease_expires_at_ms <= now;
        if terminal && now.saturating_sub(last_updated) > retention_ms {
            if let Some(generations) = remove_output(root, &row.output_id) {
                summary.outputs_reaped += 1;
                summary.generations_reaped += generations;
                if cluster_transcodes::delete_terminal(&mut connection, &row.output_id)
                    .await
                    .map_err(|err| ServiceError::backend(format!("transcode sweep: {err}")))?
                {
                    summary.rows_deleted += 1;
                }
                let _ = cluster_transcodes::clear_activity(&mut connection, &row.output_id).await;
            }
            continue;
        }
        let keep = generation_fence(row).unwrap_or(0);
        summary.generations_pruned += prune_generations(
            root,
            &row.output_id,
            keep,
            now.saturating_sub(OLD_GENERATION_RETENTION_MS),
        );
        summary.temp_files_removed +=
            remove_stale_temp_files(&root.join(&row.output_id), now, TRANSCODE_TEMP_RETENTION_MS);
    }
    // Directories no row names any more: age alone decides.
    if let Ok(entries) = std::fs::read_dir(root) {
        let cutoff = epoch_ms(now.saturating_sub(retention_ms));
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if named.contains(&name) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let untouched = newest_modified(&entry.path()).is_none_or(|modified| modified < cutoff);
            if untouched && let Some(generations) = remove_output(root, &name) {
                summary.outputs_reaped += 1;
                summary.generations_reaped += generations;
            }
        }
    }
    summary.activity_rows_removed = cluster_transcodes::prune_activity(
        &mut connection,
        ACTIVITY_RETENTION_MS.max(retention_ms),
    )
    .await
    .unwrap_or(0);
    Ok(summary)
}

/// The fence a row's current generation directory names, if any.
fn generation_fence(row: &TranscodeJob) -> Option<i64> {
    let name = Path::new(&row.staging_dir).file_name()?.to_str()?;
    name.strip_prefix("gen-")?.parse().ok()
}

/// Removes sealed generation directories of `output_id` with fence below
/// `keep` that are older than `cutoff_ms` (database clock). The current
/// generation's directory and anything at or above its fence are never
/// touched. Returns how many directories were removed.
fn prune_generations(root: &Path, output_id: &str, keep: i64, cutoff_ms: i64) -> usize {
    let dir = root.join(output_id);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let cutoff = epoch_ms(cutoff_ms);
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(fence) = name.to_str().and_then(TranscodeFence::from_name) else {
            continue;
        };
        if fence >= keep || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if newest_modified(&entry.path()).is_some_and(|modified| modified < cutoff)
            && std::fs::remove_dir_all(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// `gen-{fence:010}` parsing, matching the generation names the ownership
/// layer writes.
struct TranscodeFence;

impl TranscodeFence {
    fn from_name(name: &str) -> Option<i64> {
        name.strip_prefix("gen-")?.parse().ok()
    }
}

fn epoch_ms(ms: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// The newest modification time of a directory or any file directly inside it.
fn newest_modified(dir: &Path) -> Option<SystemTime> {
    let mut newest = std::fs::metadata(dir).and_then(|m| m.modified()).ok();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified())
                && newest.is_none_or(|current| modified > current)
            {
                newest = Some(modified);
            }
        }
    }
    newest
}

/// Removes `.tmp` files under `dir` (one generation level deep) last modified
/// more than `age_ms` before `now_ms` (the database clock). Returns how many.
fn remove_stale_temp_files(dir: &Path, now_ms: i64, age_ms: i64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let cutoff = epoch_ms(now_ms.saturating_sub(age_ms));
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            removed += remove_stale_temp_files_in(&path, cutoff);
        } else if kind.is_file() && is_stale_temp(&path, cutoff) {
            removed += 1;
        }
    }
    removed
}

fn remove_stale_temp_files_in(dir: &Path, cutoff: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_file())
                && is_stale_temp(&entry.path(), cutoff)
        })
        .filter(|entry| std::fs::remove_file(entry.path()).is_ok())
        .count()
}

fn is_stale_temp(path: &Path, cutoff: SystemTime) -> bool {
    path.extension().is_some_and(|ext| ext == "tmp")
        && path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified < cutoff)
}

/// Removes one output's whole tree, returning how many generation directories
/// went, or `None` when it could not be removed (the row must then stay so the
/// next sweep retries). A directory already gone is `Some(0)`.
fn remove_output(root: &Path, output_id: &str) -> Option<usize> {
    let dir: PathBuf = root.join(output_id);
    let generations = std::fs::read_dir(&dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .count()
    });
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Some(generations),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(error) => {
            tracing::warn!(path = %dir.display(), %error, "could not reap an expired transcode generation");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::SystemTime;

    use ferrofin_db::cluster_transcodes::{self, TranscodeJob};
    use ferrofin_db::test_support::test_db;
    use ferrofin_db::{Database, sql};

    use super::{sweep_generations, sweep_transcodes};

    fn job(output_id: &str, root: &Path) -> TranscodeJob {
        TranscodeJob {
            output_id: output_id.to_owned(),
            staging_dir: root.join(output_id).to_string_lossy().into_owned(),
            playlist_path: root
                .join(output_id)
                .join(format!("{output_id}.m3u8"))
                .to_string_lossy()
                .into_owned(),
            ..TranscodeJob::default()
        }
    }

    fn age(path: &Path) {
        let time = SystemTime::UNIX_EPOCH;
        if path.is_dir() {
            for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
                age(&entry.path());
            }
        }
        let _ = std::fs::File::open(path).and_then(|file| file.set_modified(time));
    }

    #[allow(clippy::too_many_lines)]
    async fn exercise_sweep(db: Database) {
        let root = tempfile::tempdir().expect("share");
        let root_path = root.path();
        let mut connection = db.writer().acquire().await.expect("writer");
        let live = cluster_transcodes::acquire(
            &mut connection,
            &job("out-live", root_path),
            "pod-a",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("live row");
        let live_gen = root_path.join("out-live/gen-0000000001");
        let old_gen = root_path.join("out-live/gen-0000000000");
        std::fs::create_dir_all(&live_gen).expect("live gen");
        std::fs::create_dir_all(&old_gen).expect("old gen");
        std::fs::write(old_gen.join("out-live0.ts"), b"old").expect("old segment");
        assert!(
            cluster_transcodes::set_generation(
                &mut connection,
                "out-live",
                "pod-a",
                live.fence,
                &live_gen.to_string_lossy(),
                &live_gen.join("out-live.m3u8").to_string_lossy(),
                Some(&live_gen.join("out-live-1.ts").to_string_lossy()),
            )
            .await
            .expect("name generation")
        );
        age(&old_gen);
        let stale_tmp = live_gen.join("out-live9.ts.tmp");
        std::fs::write(&stale_tmp, b"half").expect("stale tmp");
        age(&stale_tmp);
        let fresh_tmp = live_gen.join("out-live10.ts.tmp");
        std::fs::write(&fresh_tmp, b"half").expect("fresh tmp");

        let done = cluster_transcodes::acquire(
            &mut connection,
            &job("out-done", root_path),
            "pod-a",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("done row");
        let done_gen = root_path.join("out-done/gen-0000000001");
        std::fs::create_dir_all(&done_gen).expect("done gen");
        std::fs::write(done_gen.join("out-done0.ts"), b"done").expect("done segment");
        assert!(
            cluster_transcodes::finish(
                &mut connection,
                "out-done",
                "pod-a",
                done.fence,
                "finished",
                None
            )
            .await
            .expect("finish")
        );
        assert!(
            cluster_transcodes::release(&mut connection, "out-done", "pod-a", done.fence)
                .await
                .expect("release")
        );
        sql::query(
            r#"UPDATE "FerrofinTranscodeJobs" SET "UpdatedAtMs" = 0, "HeartbeatAtMs" = 0
                WHERE "OutputId" = ?1"#,
        )
        .bind("out-done")
        .execute(&mut connection)
        .await
        .expect("backdate terminal");
        drop(connection);

        let swept = sweep_generations(&db, root_path, 0).await.expect("sweep");
        assert_eq!(swept.outputs_reaped, 1, "the terminal output");
        assert_eq!(swept.rows_deleted, 1, "its row goes after its tree");
        assert_eq!(swept.generations_pruned, 1, "the sealed old generation");
        assert_eq!(swept.temp_files_removed, 1, "only the dead ffmpeg's .tmp");
        assert!(!root_path.join("out-done").exists(), "terminal tree reaped");
        assert!(live_gen.exists(), "the live generation is untouched");
        assert!(
            !old_gen.exists(),
            "a sealed generation past the window is pruned"
        );
        assert!(!stale_tmp.exists(), "the stale .tmp is removed");
        assert!(fresh_tmp.exists(), "the fresh .tmp is kept");
        let mut connection = db.writer().acquire().await.expect("writer");
        assert!(
            cluster_transcodes::by_id(&mut connection, "out-done")
                .await
                .expect("read")
                .is_none(),
            "the terminal row is deleted"
        );
        assert!(
            cluster_transcodes::by_id(&mut connection, "out-live")
                .await
                .expect("read")
                .is_some(),
            "the live row stays"
        );
    }

    #[tokio::test]
    async fn dt_08_cleanup_is_fence_aware() {
        exercise_sweep(test_db().await).await;
    }

    #[tokio::test]
    async fn dt_08_cleanup_is_fence_aware_on_postgres() {
        let Some(server) = ferrofin_db::test_support::postgres::TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db = test.open().await;
        exercise_sweep(db).await;
    }

    /// The sweep runs only under the `sweep:transcodes` lease: a pod without
    /// the lease deletes nothing, and the holder's pass does the work.
    #[tokio::test]
    async fn the_generation_sweep_runs_only_under_its_lease() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let mut connection = db.writer().acquire().await.expect("writer");
        let done = cluster_transcodes::acquire(
            &mut connection,
            &job("out-done", root.path()),
            "pod-a",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("done row");
        std::fs::create_dir_all(root.path().join("out-done/gen-0000000001")).expect("staging");
        assert!(
            cluster_transcodes::finish(
                &mut connection,
                "out-done",
                "pod-a",
                done.fence,
                "finished",
                None
            )
            .await
            .expect("finish")
        );
        assert!(
            cluster_transcodes::release(&mut connection, "out-done", "pod-a", done.fence)
                .await
                .expect("release")
        );
        sql::query(
            r#"UPDATE "FerrofinTranscodeJobs" SET "UpdatedAtMs" = 0, "HeartbeatAtMs" = 0
                WHERE "OutputId" = ?1"#,
        )
        .bind("out-done")
        .execute(&mut connection)
        .await
        .expect("backdate");
        drop(connection);

        let mut held = crate::ha_leases::HeldLease::acquire(&db, "sweep:transcodes", "pod-b")
            .await
            .expect("lease")
            .expect("pod-b holds the sweep");
        assert_eq!(
            sweep_transcodes(&db, root.path(), 0).await.expect("sweep"),
            None,
            "a pod without the lease sweeps nothing"
        );
        assert!(root.path().join("out-done").exists(), "nothing was deleted");
        held.release().await;
        let swept = sweep_transcodes(&db, root.path(), 0)
            .await
            .expect("sweep")
            .expect("the lease is free");
        assert_eq!(swept.outputs_reaped, 1);
        assert!(!root.path().join("out-done").exists());
    }
}
