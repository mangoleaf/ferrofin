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
    /// The configured client segment window plus margin; used only for sealed
    /// old generations' index window when `deletion_enabled` is true.
    pub segment_ms: i64,
    /// Whether the operator enabled segment deletion; when false the sweep
    /// never prunes segments or sealed generations.
    pub deletion_enabled: bool,
}

impl Default for SweepRetention {
    fn default() -> Self {
        Self {
            terminal_ms: GENERATION_RETENTION_MS,
            segment_ms: DEFAULT_SEGMENT_RETENTION_MS,
            deletion_enabled: true,
        }
    }
}

/// What one fence-aware cleanup pass did (DT-08).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepSummary {
    /// Old generation directories removed from live outputs.
    pub generations_pruned: usize,
    /// Segment files removed from sealed old generations.
    pub segments_pruned: usize,
    /// Hidden quarantine trees left by an interrupted reap and removed now.
    pub quarantine_removed: usize,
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
        ..SweepRetention::default()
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
        ..SweepRetention::default()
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

async fn lease_valid(db: &Database, lease: Option<&HeldLease>) -> bool {
    let Some(lease) = lease else {
        return true;
    };
    if lease.lost() {
        return false;
    }
    let Ok(mut connection) = db.pool().acquire().await else {
        return false;
    };
    lease.still_owned(&mut connection).await.unwrap_or(false)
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
        if !lease_valid(db, lease).await {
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
        if keep > 0 && retention.deletion_enabled {
            let (generations, segments) = prune_output(
                db,
                root,
                &row.output_id,
                keep,
                row.segment_extension.as_str(),
                retention,
                now,
                lease,
            )
            .await;
            summary.generations_pruned += generations;
            summary.segments_pruned += segments;
        }
        if lease_valid(db, lease).await {
            summary.temp_files_removed += remove_stale_temp_files(
                &root.join(&row.output_id),
                now,
                TRANSCODE_TEMP_RETENTION_MS,
                lease,
            );
        }
    }
    if lease_valid(db, lease).await {
        summary.quarantine_removed += reap_quarantine_trees(db, root, lease).await;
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
            if !lease_valid(db, lease).await {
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
        let mut transaction = db.begin_coordination_write().await.ok()?;
        cluster_transcodes::lock_output(&mut transaction, &expected.output_id)
            .await
            .ok()?;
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
        // Claim the row before touching its tree: a concurrent acquire now
        // sees `reaping` and refuses, while the lock serialises the check.
        if !cluster_transcodes::begin_reap(
            &mut transaction,
            &row.output_id,
            row.fencing_token,
            row.attempt,
        )
        .await
        .ok()?
        {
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
        if std::fs::rename(&quarantine, &original).is_ok()
            && let Ok(mut transaction) = db.begin_coordination_write().await
        {
            let _ = cluster_transcodes::lock_output(&mut transaction, &expected.output_id).await;
            let _ = cluster_transcodes::restore_reaped(
                &mut transaction,
                &expected.output_id,
                expected.fencing_token,
                expected.attempt,
                &expected.state,
            )
            .await;
            let _ = transaction.commit().await;
        }
        return None;
    }
    let mut transaction = db.begin_coordination_write().await.ok()?;
    cluster_transcodes::lock_output(&mut transaction, &expected.output_id)
        .await
        .ok()?;
    if !lease_still_owned(lease, &mut transaction).await {
        // The tree is already quarantined away; restoring under a lost lease
        // would let a new sweep race us. Leave the row reaping for recovery.
        return None;
    }
    let finished = match cluster_transcodes::finish_reap(
        &mut transaction,
        &expected.output_id,
        expected.fencing_token,
        expected.attempt,
    )
    .await
    {
        Ok(true) => {
            let _ = cluster_transcodes::clear_activity(&mut transaction, &expected.output_id).await;
            true
        }
        _ => false,
    };
    if finished && transaction.commit().await.is_ok() {
        Some(generations)
    } else {
        None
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
    let Ok(mut transaction) = db.begin_coordination_write().await else {
        return;
    };
    if cluster_transcodes::lock_output(&mut transaction, &row.output_id)
        .await
        .is_err()
        || !lease_still_owned(lease, &mut transaction).await
    {
        return;
    }
    if root.join(&row.output_id).exists() {
        let _ = cluster_transcodes::restore_reaped(
            &mut transaction,
            &row.output_id,
            row.fencing_token,
            row.attempt,
            "failed",
        )
        .await;
    } else if let Ok(true) = cluster_transcodes::finish_reap(
        &mut transaction,
        &row.output_id,
        row.fencing_token,
        row.attempt,
    )
    .await
    {
        let _ = cluster_transcodes::clear_activity(&mut transaction, &row.output_id).await;
    }
    let _ = transaction.commit().await;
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
        let mut transaction = db.begin_coordination_write().await.ok()?;
        cluster_transcodes::lock_output(&mut transaction, output_id)
            .await
            .ok()?;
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
    let Ok(mut transaction) = db.begin_coordination_write().await else {
        return 0;
    };
    if !lease_still_owned(lease, &mut transaction).await {
        return 0;
    }
    let pruned = cluster_transcodes::prune_activity(
        &mut transaction,
        ACTIVITY_RETENTION_MS.max(retention.terminal_ms),
    )
    .await
    .unwrap_or(0);
    if transaction.commit().await.is_err() {
        return 0;
    }
    pruned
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

/// Removes hidden `.reaping-*` quarantine trees left by an interrupted reap.
/// They are never referenced by a live generation path (the quarantine name is
/// separate and acquire always creates under the original output path), so a
/// sweep holding the lease can safely remove them. Returns how many went.
async fn reap_quarantine_trees(db: &Database, root: &Path, lease: Option<&HeldLease>) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        if !lease_valid(db, lease).await {
            break;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(".reaping-") || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Prunes expired segments from sealed old generations of `output_id` by
/// index against the configured client window. The live current generation
/// (`fence == keep`) is never touched: a long VOD or fast encode may still
/// need its early segments, and the local rolling cleaner is the only place
/// that knows the served download frontier. Sealed generation directories are
/// removed once no segment remains in them. Returns
/// `(generations_removed, segments_removed)`.
#[allow(clippy::too_many_arguments)]
async fn prune_output(
    db: &Database,
    root: &Path,
    output_id: &str,
    keep: i64,
    extension: &str,
    retention: SweepRetention,
    now_ms: i64,
    lease: Option<&HeldLease>,
) -> (usize, usize) {
    if !retention.deletion_enabled {
        return (0, 0);
    }
    let dir = root.join(output_id);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (0, 0);
    };
    let ext = if extension.is_empty() {
        ".ts"
    } else {
        extension
    };
    let mut generations = 0;
    let mut segments = 0;
    for entry in entries.flatten() {
        if !lease_valid(db, lease).await {
            break;
        }
        let name = entry.file_name();
        let Some(fence) = name.to_str().and_then(TranscodeFence::from_name) else {
            continue;
        };
        if fence >= keep || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let generation_dir = entry.path();
        let window = segment_window(&generation_dir, retention.segment_ms);
        let (removed, remaining_segments) =
            prune_generation_segments(&generation_dir, output_id, ext, window, lease);
        segments += removed;
        if remaining_segments == 0
            && !lease_lost(lease)
            && lease_valid(db, lease).await
            && std::fs::remove_dir_all(&generation_dir).is_ok()
        {
            generations += 1;
        }
    }
    let _ = now_ms;
    (generations, segments)
}

/// The number of segments the configured client window keeps at the end of an
/// old generation: `ceil(segment_ms / average segment length)`, with the
/// average read from the generation's event/VOD playlist (`#EXTINF`) and a
/// 6 s fallback when none is available. Always at least one segment.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn segment_window(dir: &Path, segment_ms: i64) -> i64 {
    let mut total = 0.0_f64;
    let mut count = 0_u32;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u8"))
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                for line in text.lines() {
                    if let Some(rest) = line.trim().strip_prefix("#EXTINF:")
                        && let Some(value) = rest.split(',').next()
                        && let Ok(seconds) = value.trim().parse::<f64>()
                        && seconds > 0.0
                    {
                        total += seconds;
                        count += 1;
                    }
                }
            }
        }
    }
    let average_ms = if count > 0 {
        (total / f64::from(count) * 1000.0).max(1000.0)
    } else {
        6000.0
    };
    let window = ((segment_ms.max(1) as f64) / average_ms).ceil() as i64;
    window.max(1)
}

/// Removes matching `{output_id}{index}{ext}` segment files older than the
/// index window of a sealed generation: the highest indices are kept (client
/// window) and lower ones removed. Returns `(removed, remaining)`.
fn prune_generation_segments(
    dir: &Path,
    output_id: &str,
    ext: &str,
    window: i64,
    lease: Option<&HeldLease>,
) -> (usize, usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut segments: Vec<(i64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let Some(index) = name
            .strip_prefix(output_id)
            .and_then(|rest| rest.strip_suffix(ext))
            .and_then(|digits| digits.parse::<i64>().ok())
            .filter(|index| *index >= 0)
        else {
            continue;
        };
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            segments.push((index, entry.path()));
        }
    }
    let Some(final_index) = segments.iter().map(|(index, _)| *index).max() else {
        return (0, 0);
    };
    let cutoff = final_index.saturating_sub(window.saturating_sub(1));
    let mut removed = 0;
    let mut remaining = 0;
    for (index, path) in segments {
        if index >= cutoff {
            remaining += 1;
            continue;
        }
        if lease_lost(lease) {
            remaining += 1;
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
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
        for index in 0..20 {
            std::fs::write(old_gen.join(format!("out-live{index}.ts")), b"old")
                .expect("old segment");
        }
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

        let retention = SweepRetention {
            terminal_ms: 0,
            segment_ms: 60_000,
            deletion_enabled: true,
        };
        let swept = sweep_generations_with_lease(&db, root_path, retention, None)
            .await
            .expect("sweep");
        assert_eq!(swept.outputs_reaped, 1, "the terminal output");
        assert_eq!(swept.rows_deleted, 1, "its row goes after its tree");
        assert_eq!(
            swept.generations_pruned, 0,
            "the sealed generation keeps its tail"
        );
        assert_eq!(
            swept.segments_pruned, 10,
            "the sealed generation keeps the last 10 segments (window)"
        );
        assert_eq!(swept.temp_files_removed, 1, "only the dead ffmpeg's .tmp");
        assert!(!root_path.join("out-done").exists(), "terminal tree reaped");
        assert!(live_gen.exists(), "the live generation is untouched");
        assert!(
            old_live_segment.exists(),
            "current-generation segments are never pruned by wall-clock age"
        );
        assert!(
            fresh_live_segment.exists(),
            "fresh current-gen segment kept"
        );
        assert!(
            old_gen.exists(),
            "the sealed generation keeps its recent tail"
        );
        for index in 0..10 {
            assert!(
                !old_gen.join(format!("out-live{index}.ts")).exists(),
                "segment {index} past the window is pruned"
            );
        }
        for index in 10..20 {
            assert!(
                old_gen.join(format!("out-live{index}.ts")).exists(),
                "segment {index} in the client window is kept"
            );
        }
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
            r#"UPDATE "FerrofinTranscodeJobs" SET "UpdatedAtMs" = 12345, "HeartbeatAtMs" = 12345
                WHERE "OutputId" = 'out-race'"#,
        )
        .execute(&mut connection)
        .await
        .expect("backdate");
        drop(connection);

        let can_fail_chmod = cfg!(unix)
            && std::fs::metadata("/proc/self").is_ok_and(|meta| {
                use std::os::unix::fs::MetadataExt as _;
                meta.uid() != 0
            });
        if can_fail_chmod {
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
                deletion_enabled: true,
            },
            None,
        )
        .await
        .expect("sweep");
        if can_fail_chmod {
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
            assert_eq!(row.updated_at_ms, 12345, "retry timing is preserved");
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
            deletion_enabled: true,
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

    /// A fast-encoded long VOD: early segments have old mtimes but are still
    /// required by the current position; with deletion enabled the sweep must
    /// keep every current-generation segment (only sealed generations prune).
    #[tokio::test]
    async fn current_generation_long_vod_segments_are_never_pruned_by_age() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let mut connection = db.writer().acquire().await.expect("writer");
        let live = cluster_transcodes::acquire(
            &mut connection,
            &job("out-vod", root.path()),
            "pod-a",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("row");
        let gen_dir = root.path().join("out-vod/gen-0000000001");
        std::fs::create_dir_all(&gen_dir).expect("gen");
        for index in 0..40 {
            let seg = gen_dir.join(format!("out-vod{index}.ts"));
            std::fs::write(&seg, b"seg").expect("segment");
            if index < 20 {
                age(&seg);
            }
        }
        assert!(
            cluster_transcodes::set_generation(
                &mut connection,
                "out-vod",
                "pod-a",
                live.fence,
                &gen_dir.to_string_lossy(),
                &gen_dir.join("out-vod.m3u8").to_string_lossy(),
                Some(&gen_dir.join("out-vod-1.ts").to_string_lossy()),
            )
            .await
            .expect("name")
        );
        drop(connection);
        let retention = SweepRetention {
            terminal_ms: 0,
            segment_ms: 1_000,
            deletion_enabled: true,
        };
        let swept = sweep_generations_with_lease(&db, root.path(), retention, None)
            .await
            .expect("sweep");
        assert_eq!(swept.segments_pruned, 0);
        for index in 0..40 {
            assert!(
                gen_dir.join(format!("out-vod{index}.ts")).exists(),
                "current segment {index} stays"
            );
        }
    }

    /// The operator disabled segment deletion: sealed generations keep every
    /// segment, while terminal trees still reap on retention.
    #[tokio::test]
    async fn deletion_disabled_keeps_sealed_generation_segments() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let mut connection = db.writer().acquire().await.expect("writer");
        let live = cluster_transcodes::acquire(
            &mut connection,
            &job("out-keep", root.path()),
            "pod-a",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("row");
        let current = root.path().join("out-keep/gen-0000000001");
        let old = root.path().join("out-keep/gen-0000000000");
        std::fs::create_dir_all(&current).expect("current");
        std::fs::create_dir_all(&old).expect("old");
        for index in 0..20 {
            std::fs::write(old.join(format!("out-keep{index}.ts")), b"old").expect("old seg");
            age(&old.join(format!("out-keep{index}.ts")));
        }
        assert!(
            cluster_transcodes::set_generation(
                &mut connection,
                "out-keep",
                "pod-a",
                live.fence,
                &current.to_string_lossy(),
                &current.join("out-keep.m3u8").to_string_lossy(),
                Some(&current.join("out-keep-1.ts").to_string_lossy()),
            )
            .await
            .expect("name")
        );
        drop(connection);
        let retention = SweepRetention {
            terminal_ms: 0,
            segment_ms: 1_000,
            deletion_enabled: false,
        };
        let swept = sweep_generations_with_lease(&db, root.path(), retention, None)
            .await
            .expect("sweep");
        assert_eq!(swept.segments_pruned, 0);
        assert_eq!(swept.generations_pruned, 0);
        for index in 0..20 {
            assert!(old.join(format!("out-keep{index}.ts")).exists());
        }
    }

    /// A crash after a terminal row was renamed to quarantine leaves both the
    /// `reaping` row and the hidden tree: the next sweep finishes the row and
    /// removes the quarantine tree instead of leaking it.
    #[tokio::test]
    async fn crash_recovery_cleans_a_hidden_quarantine_tree_and_reaping_row() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("share");
        let mut connection = db.writer().acquire().await.expect("writer");
        let done = cluster_transcodes::acquire(
            &mut connection,
            &job("out-crash", root.path()),
            "pod-a",
            60_000,
        )
        .await
        .expect("acquire")
        .expect("row");
        assert!(
            cluster_transcodes::finish(
                &mut connection,
                "out-crash",
                "pod-a",
                done.fence,
                "finished",
                None
            )
            .await
            .expect("finish")
        );
        assert!(
            cluster_transcodes::release(&mut connection, "out-crash", "pod-a", done.fence)
                .await
                .expect("release")
        );
        assert!(
            cluster_transcodes::begin_reap(&mut connection, "out-crash", done.fence, 0)
                .await
                .expect("begin reap")
        );
        drop(connection);
        let quarantine = root.path().join(".reaping-out-crash-999-0");
        std::fs::create_dir_all(quarantine.join("gen-0000000001")).expect("quarantine");
        std::fs::write(quarantine.join("gen-0000000001/out-crash0.ts"), b"old").expect("seg");
        let swept = sweep_generations_with_lease(&db, root.path(), SweepRetention::default(), None)
            .await
            .expect("sweep");
        assert_eq!(swept.quarantine_removed, 1);
        assert!(!quarantine.exists());
        let mut connection = db.writer().acquire().await.expect("writer");
        assert!(
            cluster_transcodes::by_id(&mut connection, "out-crash")
                .await
                .expect("read")
                .is_none(),
            "the orphaned reaping row is finished"
        );
    }

    /// Concurrent terminal sweep and acquire: whichever wins, the resulting
    /// live generation directory is intact and no quarantine tree leaks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::too_many_lines)]
    async fn concurrent_terminal_reap_and_acquire_never_deletes_the_new_generation() {
        for round in 0..8 {
            let db = test_db().await;
            let root = tempfile::tempdir().expect("share");
            let output_id = format!("out-race-{round}");
            let mut connection = db.writer().acquire().await.expect("writer");
            let done = cluster_transcodes::acquire(
                &mut connection,
                &job(&output_id, root.path()),
                "pod-a",
                60_000,
            )
            .await
            .expect("acquire")
            .expect("row");
            let old_gen = root.path().join(&output_id).join("gen-0000000001");
            std::fs::create_dir_all(&old_gen).expect("old gen");
            std::fs::write(old_gen.join(format!("{output_id}0.ts")), b"old").expect("seg");
            assert!(
                cluster_transcodes::finish(
                    &mut connection,
                    &output_id,
                    "pod-a",
                    done.fence,
                    "finished",
                    None
                )
                .await
                .expect("finish")
            );
            assert!(
                cluster_transcodes::release(&mut connection, &output_id, "pod-a", done.fence)
                    .await
                    .expect("release")
            );
            sql::query(
                r#"UPDATE "FerrofinTranscodeJobs" SET "UpdatedAtMs" = 0, "HeartbeatAtMs" = 0
                    WHERE "OutputId" = ?1"#,
            )
            .bind(&output_id)
            .execute(&mut connection)
            .await
            .expect("backdate");
            drop(connection);

            let sweep_db = db.clone();
            let acquire_db = db.clone();
            let sweep_root = root.path().to_path_buf();
            let acquire_id = output_id.clone();
            let acquire_root = root.path().to_path_buf();
            let (swept, acquired) = tokio::join!(
                async move {
                    sweep_generations_with_lease(
                        &sweep_db,
                        &sweep_root,
                        SweepRetention {
                            terminal_ms: 0,
                            ..SweepRetention::default()
                        },
                        None,
                    )
                    .await
                    .expect("sweep")
                },
                async move {
                    let mut conn = acquire_db.writer().acquire().await.expect("writer");
                    let result = cluster_transcodes::acquire(
                        &mut conn,
                        &job(&acquire_id, &acquire_root),
                        "pod-b",
                        60_000,
                    )
                    .await
                    .expect("acquire");
                    if let Some(acquired) = result {
                        let gen_dir = acquire_root
                            .join(&acquire_id)
                            .join(format!("gen-{:010}", acquired.fence));
                        std::fs::create_dir_all(&gen_dir).expect("new gen");
                        std::fs::write(gen_dir.join(format!("{acquire_id}1.ts")), b"new")
                            .expect("new seg");
                        return Some((acquired, gen_dir));
                    }
                    None
                }
            );
            let (acquired, gen_dir) = acquired.expect("the output is acquirable after/before reap");
            assert!(
                gen_dir.exists(),
                "{swept:?} deleted the new generation {gen_dir:?}"
            );
            let mut connection = db.writer().acquire().await.expect("writer");
            let row = cluster_transcodes::by_id(&mut connection, &output_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.fencing_token, acquired.fence);
            assert!(
                row.state == "starting" || row.state == "running" || row.state == "finished",
                "unexpected state {}",
                row.state
            );
            let hidden: Vec<_> = std::fs::read_dir(root.path())
                .expect("root")
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(".reaping-"))
                })
                .collect();
            assert!(hidden.is_empty(), "quarantine leaked: {hidden:?}");
        }
    }

    /// Concurrent orphan sweep and acquire: the old orphan tree may be reaped,
    /// but a generation created by the acquire is never moved or deleted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_orphan_reap_and_acquire_never_deletes_the_new_generation() {
        for round in 0..8 {
            let db = test_db().await;
            let root = tempfile::tempdir().expect("share");
            let output_id = format!("out-orphan-{round}");
            let orphan = root.path().join(&output_id).join("gen-0000000001");
            std::fs::create_dir_all(&orphan).expect("orphan");
            std::fs::write(orphan.join(format!("{output_id}0.ts")), b"old").expect("seg");
            age(&root.path().join(&output_id));
            let sweep_db = db.clone();
            let acquire_db = db.clone();
            let sweep_root = root.path().to_path_buf();
            let acquire_root = root.path().to_path_buf();
            let acquire_id = output_id.clone();
            let (swept, acquired) = tokio::join!(
                async move {
                    sweep_generations_with_lease(
                        &sweep_db,
                        &sweep_root,
                        SweepRetention {
                            terminal_ms: 0,
                            ..SweepRetention::default()
                        },
                        None,
                    )
                    .await
                    .expect("sweep")
                },
                async move {
                    let mut conn = acquire_db.writer().acquire().await.expect("writer");
                    let result = cluster_transcodes::acquire(
                        &mut conn,
                        &job(&acquire_id, &acquire_root),
                        "pod-b",
                        60_000,
                    )
                    .await
                    .expect("acquire");
                    let acquired = result.expect("fresh output");
                    // Imitate the manager creating the generation after claim.
                    let gen_dir = acquire_root
                        .join(&acquire_id)
                        .join(format!("gen-{:010}", acquired.fence));
                    std::fs::create_dir_all(&gen_dir).expect("new gen");
                    std::fs::write(gen_dir.join(format!("{acquire_id}1.ts")), b"new")
                        .expect("new seg");
                    (acquired, gen_dir)
                }
            );
            let (_, gen_dir) = acquired;
            assert!(
                gen_dir.exists(),
                "{swept:?} deleted the new generation {gen_dir:?}"
            );
            let hidden: Vec<_> = std::fs::read_dir(root.path())
                .expect("root")
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(".reaping-"))
                })
                .collect();
            assert!(hidden.is_empty(), "quarantine leaked: {hidden:?}");
        }
    }
}
