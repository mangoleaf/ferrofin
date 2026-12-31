//! Fence-aware transcode cleanup for the HA cluster (DT-08, design 8.5).
//!
//! The sweep runs under the `sweep:transcodes` lease so two pods never reap
//! the same generation. It reads every job row on the database clock first,
//! then releases the reader connection before walking the share; database
//! connections are taken only briefly to claim a terminal row (`reaping`),
//! rename its directory out of the way, and delete/restore the row. A live
//! row's current generation is never removed, nor anything at or above its
//! fence; sealed generations and current-generation segments past the client
//! retention window are pruned, a terminal row past retention loses its tree
//! and then its row, and stale `.tmp` files are removed. If the database cannot
//! be read nothing is deleted, and a lost sweep lease stops the deletion.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use ferrofin_db::Database;
use ferrofin_db::cluster_transcodes::{self, TranscodeJob};
use ferrofin_traits::error::ServiceError;

use crate::ha_leases::HeldLease;

/// How long a terminal row's output tree is kept before the sweep reaps it
/// (design O-12: 24 h).
pub const GENERATION_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// How long a `.tmp` file may sit in a generation before it belongs to a dead
/// ffmpeg. The design names the 10 s job lease; 60 s is a conservative margin
/// for a slow segment write on a network share.
pub const TRANSCODE_TEMP_RETENTION_MS: i64 = 60_000;

/// Margin added to the configured segment retention before the sweep prunes a
/// segment (design 8.5 step 2: the client window plus a margin).
pub const SEGMENT_RETENTION_MARGIN_MS: i64 = 60_000;

/// Default segment retention when no configured value is supplied: the
/// default `segment_keep_seconds` (720 s) plus the margin.
pub const DEFAULT_SEGMENT_RETENTION_MS: i64 = 720_000 + SEGMENT_RETENTION_MARGIN_MS;

/// How long stale per-pod activity rows are kept before pruning.
pub const ACTIVITY_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// Retention windows for one sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweepRetention {
    /// Terminal rows/trees kept this long after their last update.
    pub terminal_ms: i64,
    /// Segments older than this are pruned in current and sealed generations.
    pub segment_ms: i64,
}

impl Default for SweepRetention {
    fn default() -> Self {
        Self {
            terminal_ms: GENERATION_RETENTION_MS,
            segment_ms: DEFAULT_SEGMENT_RETENTION_MS,
        }
    }
}

/// What one fence-aware cleanup pass did (DT-08).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepSummary {
    /// Old generation directories removed from live outputs.
    pub generations_pruned: usize,
    /// Segment files removed from current or sealed generations.
    pub segments_pruned: usize,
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
    let retention = SweepRetention {
        terminal_ms: retention_ms,
        segment_ms: DEFAULT_SEGMENT_RETENTION_MS,
    };
    sweep_transcodes_with_retention(db, root, retention).await
}

/// Like [`sweep_transcodes`], with explicit terminal and segment retention
/// windows (the server threads the configured segment retention in here).
///
/// # Errors
/// A database error: with the database unreachable nothing is deleted.
pub async fn sweep_transcodes_with_retention(
    db: &Database,
    root: &Path,
    retention: SweepRetention,
) -> Result<Option<SweepSummary>, ServiceError> {
    let Some(mut lease) =
        HeldLease::acquire(db, "sweep:transcodes", &crate::ha_leases::instance_id()).await?
    else {
        return Ok(None);
    };
    lease.start_renewal();
    let swept = sweep_generations_with_lease(db, root, retention, Some(&lease)).await;
    lease.release().await;
    swept.map(Some)
}

/// The cleanup itself, for a caller that already holds `sweep:transcodes`.
///
/// # Errors
/// A database error: with the database unreachable nothing is deleted.
pub async fn sweep_generations(
    db: &Database,
    root: &Path,
    retention_ms: i64,
) -> Result<SweepSummary, ServiceError> {
    let retention = SweepRetention {
        terminal_ms: retention_ms,
        segment_ms: DEFAULT_SEGMENT_RETENTION_MS,
    };
    sweep_generations_with_lease(db, root, retention, None).await
}

fn lease_lost(lease: Option<&HeldLease>) -> bool {
    lease.is_some_and(HeldLease::lost)
}

async fn lease_still_owned(
    lease: Option<&HeldLease>,
    transaction: &mut ferrofin_db::sql::Tx<'_>,
) -> bool {
    let Some(lease) = lease else {
        return true;
    };
    if lease.lost() {
        return false;
    }
    lease.still_owned(transaction).await.unwrap_or(false)
}

static QUARANTINE_SEQ: AtomicU64 = AtomicU64::new(0);

fn quarantine_path(root: &Path, output_id: &str) -> PathBuf {
    let seq = QUARANTINE_SEQ.fetch_add(1, Ordering::Relaxed);
    root.join(format!(".reaping-{output_id}-{}-{seq}", std::process::id()))
}

async fn sweep_generations_with_lease(
    db: &Database,
    root: &Path,
    retention: SweepRetention,
    lease: Option<&HeldLease>,
) -> Result<SweepSummary, ServiceError> {
    // Hold no connection across the filesystem walk: read the snapshot on the
    // reader pool and drop it before touching the share.
    let (now, rows) = {
        let mut connection = db
            .pool()
            .acquire()
            .await
            .map_err(|err| ServiceError::backend(format!("transcode sweep: {err}")))?;
        let now = cluster_transcodes::db_now_ms(&mut connection)
            .await
            .map_err(|err| ServiceError::backend(format!("transcode sweep: {err}")))?;
        let rows = cluster_transcodes::all(&mut connection)
            .await
            .map_err(|err| ServiceError::backend(format!("transcode sweep: {err}")))?;
        (now, rows)
    };

    let mut summary = SweepSummary::default();
    let mut named = std::collections::HashSet::new();
    for row in &rows {
        if lease_lost(lease) {
            break;
        }
        named.insert(row.output_id.clone());
        let last_updated = row.updated_at_ms.max(row.heartbeat_at_ms);
        let terminal = matches!(row.state.as_str(), "finished" | "failed")
            && row.owner_instance_id.is_none()
            && row.lease_expires_at_ms <= now
            && now.saturating_sub(last_updated) > retention.terminal_ms;
        if terminal {
            if let Some(generations) =
                reap_terminal(db, root, row, now, retention.terminal_ms, lease).await
            {
                summary.outputs_reaped += 1;
                summary.generations_reaped += generations;
                summary.rows_deleted += 1;
            }
            continue;
        }
        if row.state == "reaping" {
            recover_reaping(db, root, row, lease).await;
            continue;
        }
        let keep = generation_fence(row).unwrap_or(0);
        if keep > 0 {
            let (generations, segments) = prune_output(
                root,
                &row.output_id,
                keep,
                row.segment_extension.as_str(),
                now,
                retention.segment_ms,
                lease,
            );
            summary.generations_pruned += generations;
            summary.segments_pruned += segments;
        }
        summary.temp_files_removed += remove_stale_temp_files(
            &root.join(&row.output_id),
            now,
            TRANSCODE_TEMP_RETENTION_MS,
            lease,
        );
    }

    // Directories no row names any more: age alone decides, but claim the name
    // under the writer lock and rename it out of the way before any deletion
    // so a concurrent acquire cannot create its generation inside a tree being
    // reaped.
    if !lease_lost(lease)
        && let Ok(entries) = std::fs::read_dir(root)
    {
        let cutoff = epoch_ms(now.saturating_sub(retention.terminal_ms));
        for entry in entries.flatten() {
            if lease_lost(lease) {
                break;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.')
                || named.contains(&name)
                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                continue;
            }
            if newest_modified(&entry.path()).is_some_and(|modified| modified >= cutoff) {
                continue;
            }
            if let Some(generations) = reap_orphan_output(db, root, &name, lease).await {
                summary.outputs_reaped += 1;
                summary.generations_reaped += generations;
            }
        }
    }

    if !lease_lost(lease) {
        summary.activity_rows_removed = prune_activity(db, retention, lease).await;
    }
    Ok(summary)
}

/// Reaps one terminal row: atomically transitions it to `reaping` and renames
/// its tree to a quarantine path inside one short writer transaction (so a
/// concurrent acquire cannot start a generation under it), removes the
/// quarantined tree outside the transaction, then deletes the row only if it
/// is still the same reaping `(fence, attempt)`. Returns the number of
/// generation directories removed when the row was deleted.
async fn reap_terminal(
    db: &Database,
    root: &Path,
    expected: &TranscodeJob,
    now: i64,
    retention_ms: i64,
    lease: Option<&HeldLease>,
) -> Option<usize> {
    let original = root.join(&expected.output_id);
    let quarantine = quarantine_path(root, &expected.output_id);
    let renamed = {
        let mut transaction = db.writer().begin_write().await.ok()?;
        if !lease_still_owned(lease, &mut transaction).await {
            return None;
        }
        let row = cluster_transcodes::by_id(&mut transaction, &expected.output_id)
            .await
            .ok()??;
        let last_updated = row.updated_at_ms.max(row.heartbeat_at_ms);
        let still_terminal = matches!(row.state.as_str(), "finished" | "failed")
            && row.owner_instance_id.is_none()
            && row.lease_expires_at_ms <= now
            && now.saturating_sub(last_updated) > retention_ms
            && row.fencing_token == expected.fencing_token
            && row.attempt == expected.attempt;
        if !still_terminal {
            return None;
        }
        let generations = count_generations(&original);
        let renamed = match std::fs::rename(&original, &quarantine) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::warn!(path = %original.display(), %error, "cannot quarantine an expired transcode generation");
                return None;
            }
        };
        if !cluster_transcodes::begin_reap(
            &mut transaction,
            &row.output_id,
            row.fencing_token,
            row.attempt,
        )
        .await
        .ok()?
        {
            if renamed {
                let _ = std::fs::rename(&quarantine, &original);
            }
            return None;
        }
        if transaction.commit().await.is_err() {
            if renamed {
                let _ = std::fs::rename(&quarantine, &original);
            }
            return None;
        }
        Some((renamed, generations))
    }?;
    let (renamed, generations) = renamed;
    if renamed && let Err(error) = std::fs::remove_dir_all(&quarantine) {
        tracing::warn!(path = %quarantine.display(), %error, "could not remove a quarantined expired transcode generation; restoring");
        if std::fs::rename(&quarantine, &original).is_ok() {
            let mut short = db.writer().acquire().await.ok()?;
            let _ = cluster_transcodes::restore_reaped(
                &mut short,
                &expected.output_id,
                expected.fencing_token,
                expected.attempt,
                &expected.state,
            )
            .await;
        }
        return None;
    }
    let mut short = db.writer().acquire().await.ok()?;
    if lease.is_some() && lease_lost(lease) {
        // The tree is already quarantined away; restoring under a lost lease
        // would let a new sweep race us. Leave the row reaping for recovery.
        return None;
    }
    match cluster_transcodes::finish_reap(
        &mut short,
        &expected.output_id,
        expected.fencing_token,
        expected.attempt,
    )
    .await
    {
        Ok(true) => {
            let _ = cluster_transcodes::clear_activity(&mut short, &expected.output_id).await;
            Some(generations)
        }
        _ => None,
    }
}

/// A row left in `reaping` by a sweep that crashed: if its directory is gone,
/// finish deleting the row; otherwise restore it to `failed` so the next sweep
/// retries it.
async fn recover_reaping(
    db: &Database,
    root: &Path,
    row: &TranscodeJob,
    lease: Option<&HeldLease>,
) {
    if lease_lost(lease) {
        return;
    }
    let Ok(mut connection) = db.writer().acquire().await else {
        return;
    };
    if let Some(lease) = lease
        && !lease_still_owned_conn(lease, &mut connection).await
    {
        return;
    }
    if root.join(&row.output_id).exists() {
        let _ = cluster_transcodes::restore_reaped(
            &mut connection,
            &row.output_id,
            row.fencing_token,
            row.attempt,
            "failed",
        )
        .await;
    } else if let Ok(true) = cluster_transcodes::finish_reap(
        &mut connection,
        &row.output_id,
        row.fencing_token,
        row.attempt,
    )
    .await
    {
        let _ = cluster_transcodes::clear_activity(&mut connection, &row.output_id).await;
    }
}

async fn lease_still_owned_conn(
    lease: &HeldLease,
    connection: &mut ferrofin_db::sql::Conn<'_>,
) -> bool {
    if lease.lost() {
        return false;
    }
    lease.still_owned(connection).await.unwrap_or(false)
}

/// Reaps an output directory no row names. The absence check and the rename
/// happen inside one writer transaction, so an acquire that wins the race
/// after it commits creates a fresh directory at the original path while the
/// old tree is already at the quarantine path.
async fn reap_orphan_output(
    db: &Database,
    root: &Path,
    output_id: &str,
    lease: Option<&HeldLease>,
) -> Option<usize> {
    let original = root.join(output_id);
    let quarantine = quarantine_path(root, output_id);
    let generations = {
        let mut transaction = db.writer().begin_write().await.ok()?;
        if !lease_still_owned(lease, &mut transaction).await {
            return None;
        }
        if cluster_transcodes::by_id(&mut transaction, output_id)
            .await
            .ok()?
            .is_some()
        {
            return None;
        }
        let generations = count_generations(&original);
        match std::fs::rename(&original, &quarantine) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(path = %original.display(), %error, "cannot quarantine an orphaned transcode tree");
                return None;
            }
        }
        if transaction.commit().await.is_err() {
            let _ = std::fs::rename(&quarantine, &original);
            return None;
        }
        generations
    };
    if let Err(error) = std::fs::remove_dir_all(&quarantine) {
        tracing::warn!(path = %quarantine.display(), %error, "could not remove a quarantined orphan transcode tree");
        let _ = std::fs::rename(&quarantine, &original);
        return None;
    }
    Some(generations)
}

async fn prune_activity(
    db: &Database,
    retention: SweepRetention,
    lease: Option<&HeldLease>,
) -> u64 {
    if lease_lost(lease) {
        return 0;
    }
    let Ok(mut connection) = db.writer().acquire().await else {
        return 0;
    };
    if let Some(lease) = lease
        && !lease_still_owned_conn(lease, &mut connection).await
    {
        return 0;
    }
    cluster_transcodes::prune_activity(
        &mut connection,
        ACTIVITY_RETENTION_MS.max(retention.terminal_ms),
    )
    .await
    .unwrap_or(0)
}

/// The fence a row's current generation directory names, if any.
fn generation_fence(row: &TranscodeJob) -> Option<i64> {
    let name = Path::new(&row.staging_dir).file_name()?.to_str()?;
    name.strip_prefix("gen-")?.parse().ok()
}

fn count_generations(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .count()
    })
}

fn epoch_ms(ms: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// The newest modification time of a directory or any file below it (recursive,
/// so an old directory containing fresh files is not mistaken for untouched).
fn newest_modified(dir: &Path) -> Option<SystemTime> {
    let mut newest = std::fs::metadata(dir).and_then(|m| m.modified()).ok();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return newest;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let modified = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            newest_modified(&path)
        } else {
            entry.metadata().and_then(|m| m.modified()).ok()
        };
        if let Some(modified) = modified
            && newest.is_none_or(|current| modified > current)
        {
            newest = Some(modified);
        }
    }
    newest
}

/// Prunes expired segments from every generation of `output_id`, and removes
/// sealed generation directories once no segment remains in them. The current
/// generation (fence == `keep`) is never removed, only its expired segments.
/// Returns `(generations_removed, segments_removed)`.
fn prune_output(
    root: &Path,
    output_id: &str,
    keep: i64,
    extension: &str,
    now_ms: i64,
    segment_retention_ms: i64,
    lease: Option<&HeldLease>,
) -> (usize, usize) {
    let dir = root.join(output_id);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (0, 0);
    };
    let cutoff = epoch_ms(now_ms.saturating_sub(segment_retention_ms));
    let ext = if extension.is_empty() {
        ".ts"
    } else {
        extension
    };
    let mut generations = 0;
    let mut segments = 0;
    for entry in entries.flatten() {
        if lease_lost(lease) {
            break;
        }
        let name = entry.file_name();
        let Some(fence) = name.to_str().and_then(TranscodeFence::from_name) else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let generation_dir = entry.path();
        let (removed, remaining_segments) =
            prune_generation_segments(&generation_dir, output_id, ext, cutoff, lease);
        segments += removed;
        if fence < keep
            && remaining_segments == 0
            && !lease_lost(lease)
            && std::fs::remove_dir_all(&generation_dir).is_ok()
        {
            generations += 1;
        }
    }
    (generations, segments)
}

/// Removes matching `{output_id}{index}{ext}` segment files older than
/// `cutoff` in one generation directory. Returns `(removed, remaining)`.
fn prune_generation_segments(
    dir: &Path,
    output_id: &str,
    ext: &str,
    cutoff: SystemTime,
    lease: Option<&HeldLease>,
) -> (usize, usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut removed = 0;
    let mut remaining = 0;
    for entry in entries.flatten() {
        if lease_lost(lease) {
            remaining += 1;
            break;
        }
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let is_segment = name
            .strip_prefix(output_id)
            .and_then(|rest| rest.strip_suffix(ext))
            .and_then(|digits| digits.parse::<i64>().ok())
            .is_some_and(|index| index >= 0);
        if !is_segment {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified < cutoff);
        if stale && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        } else {
            remaining += 1;
        }
    }
    (removed, remaining)
}

/// `gen-{fence:010}` parsing, matching the generation names the ownership
/// layer writes.
struct TranscodeFence;

impl TranscodeFence {
    fn from_name(name: &str) -> Option<i64> {
        name.strip_prefix("gen-")?.parse().ok()
    }
}

/// Removes `.tmp` files under `dir` (one generation level deep) last modified
/// more than `age_ms` before `now_ms` (the database clock). Returns how many.
fn remove_stale_temp_files(
    dir: &Path,
    now_ms: i64,
    age_ms: i64,
    lease: Option<&HeldLease>,
) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let cutoff = epoch_ms(now_ms.saturating_sub(age_ms));
    let mut removed = 0;
    for entry in entries.flatten() {
        if lease_lost(lease) {
            break;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            removed += remove_stale_temp_files_in(&path, cutoff, lease);
        } else if kind.is_file()
            && is_stale_temp(&path, cutoff)
            && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

fn remove_stale_temp_files_in(dir: &Path, cutoff: SystemTime, lease: Option<&HeldLease>) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        if lease_lost(lease) {
            break;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_file())
            && is_stale_temp(&entry.path(), cutoff)
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

fn is_stale_temp(path: &Path, cutoff: SystemTime) -> bool {
    path.extension().is_some_and(|ext| ext == "tmp")
        && path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified < cutoff)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::SystemTime;

    use ferrofin_db::cluster_transcodes::{self, TranscodeJob};
    use ferrofin_db::test_support::test_db;
    use ferrofin_db::{Database, sql};

    use super::{
        DEFAULT_SEGMENT_RETENTION_MS, SweepRetention, sweep_generations_with_lease,
        sweep_transcodes,
    };

    fn job(output_id: &str, root: &Path) -> TranscodeJob {
        TranscodeJob {
            output_id: output_id.to_owned(),
            staging_dir: root.join(output_id).to_string_lossy().into_owned(),
            playlist_path: root
                .join(output_id)
                .join(format!("{output_id}.m3u8"))
                .to_string_lossy()
                .into_owned(),
            segment_extension: ".ts".to_owned(),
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
        let old_live_segment = live_gen.join("out-live8.ts");
        std::fs::write(&old_live_segment, b"old live").expect("old live segment");
        age(&old_live_segment);
        let fresh_live_segment = live_gen.join("out-live9.ts");
        std::fs::write(&fresh_live_segment, b"fresh live").expect("fresh live segment");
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

        let swept = sweep_generations_with_lease(
            &db,
            root_path,
            SweepRetention {
                terminal_ms: 0,
                segment_ms: DEFAULT_SEGMENT_RETENTION_MS,
            },
            None,
        )
        .await
        .expect("sweep");
        assert_eq!(swept.outputs_reaped, 1, "the terminal output");
        assert_eq!(swept.rows_deleted, 1, "its row goes after its tree");
        assert_eq!(swept.generations_pruned, 1, "the sealed old generation");
        assert_eq!(swept.segments_pruned, 2, "old sealed and old live segments");
        assert_eq!(swept.temp_files_removed, 1, "only the dead ffmpeg's .tmp");
        assert!(!root_path.join("out-done").exists(), "terminal tree reaped");
        assert!(live_gen.exists(), "the live generation is untouched");
        assert!(!old_live_segment.exists(), "old current-gen segment pruned");
        assert!(
            fresh_live_segment.exists(),
            "fresh current-gen segment kept"
        );
        assert!(!old_gen.exists(), "an emptied sealed generation is removed");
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

    /// A terminal reap claims the row as `reaping` before touching the tree,
    /// so a concurrent acquire cannot start a new generation under it; when
    /// deletion fails the row and tree are restored, and the tree is never
    /// deleted after a new generation was created.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn terminal_reap_blocks_acquire_and_restores_on_delete_failure() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let mut connection = db.writer().acquire().await.expect("writer");
        let done = cluster_transcodes::acquire(
            &mut connection,
            &job("out-race", root.path()),
            "pod-a",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("row");
        let generation_dir = root.path().join("out-race/gen-0000000001");
        std::fs::create_dir_all(&generation_dir).expect("gen");
        std::fs::write(generation_dir.join("out-race0.ts"), b"done").expect("segment");
        assert!(
            cluster_transcodes::finish(
                &mut connection,
                "out-race",
                "pod-a",
                done.fence,
                "finished",
                None
            )
            .await
            .expect("finish")
        );
        assert!(
            cluster_transcodes::release(&mut connection, "out-race", "pod-a", done.fence)
                .await
                .expect("release")
        );
        assert!(
            cluster_transcodes::begin_reap(&mut connection, "out-race", done.fence, 0)
                .await
                .expect("begin reap")
        );
        assert!(
            cluster_transcodes::acquire(
                &mut connection,
                &job("out-race", root.path()),
                "pod-b",
                60_000
            )
            .await
            .expect("acquire")
            .is_none(),
            "a reaping row is not acquired"
        );
        assert!(
            cluster_transcodes::restore_reaped(
                &mut connection,
                "out-race",
                done.fence,
                0,
                "finished"
            )
            .await
            .expect("restore")
        );
        sql::query(
            r#"UPDATE "FerrofinTranscodeJobs" SET "UpdatedAtMs" = 0, "HeartbeatAtMs" = 0
                WHERE "OutputId" = 'out-race'"#,
        )
        .execute(&mut connection)
        .await
        .expect("backdate");
        drop(connection);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut permissions = std::fs::metadata(&generation_dir)
                .expect("meta")
                .permissions();
            permissions.set_mode(0o500);
            std::fs::set_permissions(&generation_dir, permissions).expect("chmod");
        }
        let swept = sweep_generations_with_lease(
            &db,
            root.path(),
            SweepRetention {
                terminal_ms: 0,
                segment_ms: DEFAULT_SEGMENT_RETENTION_MS,
            },
            None,
        )
        .await
        .expect("sweep");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut permissions = std::fs::metadata(&generation_dir)
                .expect("meta")
                .permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(&generation_dir, permissions).expect("chmod back");
            assert_eq!(swept.outputs_reaped, 0, "failed removal reaps nothing");
            assert!(root.path().join("out-race").exists(), "tree restored");
            let mut connection = db.writer().acquire().await.expect("writer");
            let row = cluster_transcodes::by_id(&mut connection, "out-race")
                .await
                .expect("read")
                .expect("row restored");
            assert_eq!(row.state, "finished");
        }
    }

    /// A stale sweep lease deletes nothing, and the next holder can reap.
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
        std::fs::write(
            root.path().join("out-done/gen-0000000001/out-done0.ts"),
            b"x",
        )
        .expect("seg");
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
        let retention = SweepRetention {
            terminal_ms: 0,
            segment_ms: DEFAULT_SEGMENT_RETENTION_MS,
        };
        assert_eq!(
            sweep_transcodes(&db, root.path(), 0).await.expect("sweep"),
            None,
            "a pod without the lease sweeps nothing"
        );
        assert!(root.path().join("out-done").exists());
        // Lose the lease while the pass would run: nothing is deleted.
        let mut connection = db.writer().acquire().await.expect("writer");
        ferrofin_db::cluster_leases::expire(&mut connection, "sweep:transcodes")
            .await
            .expect("expire lease");
        drop(connection);
        let lost = sweep_generations_with_lease(&db, root.path(), retention, Some(&held))
            .await
            .expect("sweep");
        assert_eq!(lost.outputs_reaped, 0, "a lost lease deletes nothing");
        assert!(root.path().join("out-done").exists());
        held.release().await;

        assert_eq!(
            sweep_transcodes(&db, root.path(), 0).await.expect("sweep"),
            Some(super::SweepSummary {
                outputs_reaped: 1,
                generations_reaped: 1,
                rows_deleted: 1,
                ..super::SweepSummary::default()
            }),
            "the next lease holder reaps"
        );
        assert!(!root.path().join("out-done").exists());
    }

    /// A database that cannot be read deletes nothing.
    #[tokio::test]
    async fn sweep_deletes_nothing_when_the_database_is_unreachable() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let mut connection = db.writer().acquire().await.expect("writer");
        let done = cluster_transcodes::acquire(
            &mut connection,
            &job("out-closed", root.path()),
            "pod-a",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("done row");
        std::fs::create_dir_all(root.path().join("out-closed/gen-0000000001")).expect("staging");
        assert!(
            cluster_transcodes::finish(
                &mut connection,
                "out-closed",
                "pod-a",
                done.fence,
                "finished",
                None
            )
            .await
            .expect("finish")
        );
        drop(connection);
        db.close().await;
        assert!(sweep_transcodes(&db, root.path(), 0).await.is_err());
        assert!(root.path().join("out-closed").exists());
    }
}
