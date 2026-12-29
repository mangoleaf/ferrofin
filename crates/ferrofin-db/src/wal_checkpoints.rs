//! WAL checkpoints taken off the writer connection.
//!
//! SQLite checkpoints a WAL database automatically: once a commit leaves the
//! log at its `wal_autocheckpoint` threshold (1,000 frames), that commit folds
//! the log back into the database file before it returns, and syncs both
//! files. The commit runs on [`Database::writer`](crate::Database::writer), the
//! one connection every write queues on, so each write behind it waits out the
//! copy and the syncs. In a memory-limited container, where the kernel throttles
//! a burst of dirty pages, that took up to 2 s, and in the v1.5.0 ramp gate
//! `POST /Sessions/Playing` stalled with it (gl-1245). Under `synchronous=NORMAL`
//! a WAL commit never syncs by itself: the checkpoint is the only thing a write
//! waits on the disk for.
//!
//! So the writer keeps SQLite's threshold but gives the work away. Its WAL hook
//! ([`WalCheckpoints::take_over`]) only wakes [`run`], which checkpoints on a
//! connection of its own. A `PASSIVE` checkpoint takes the checkpointer lock
//! and never the writer's, so commits go on appending to the log while it
//! copies pages back and syncs. The sync points and the threshold are SQLite's
//! own. The one difference is when a commit returns: the commit that crosses
//! the threshold no longer waits for the checkpoint's syncs, which
//! `synchronous=NORMAL` never promised it would.
//!
//! That off-writer pass never restarts the log under sustained writes: the
//! writer keeps appending while it copies, so no pass folds the whole log back,
//! and the file grows without bound (gl-2179). So once a pass leaves the log
//! past its size limit (gl-297's `journal_size_limit`), [`run`] catches up on
//! the writer connection itself, where no commit can append meanwhile; that pass
//! folds the whole log and the next write restarts it, as in stock SQLite. The
//! catch-up is where a write does wait on the checkpoint's syncs again — the
//! off-writer passes defer the database-file sync (SQLite syncs only on reaching
//! the log's live end, which they never do), so the catch-up pays it for the
//! pages they copied, up to about the cap. That is the stall gl-1245 moved off
//! the writer, now bounded to about once per cap instead of every 1,000 frames
//! (gl-1249).

use std::ffi::{c_char, c_int, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};

use libsqlite3_sys as ffi;
use sqlx::SqlitePool;
use tokio::sync::{Mutex, Notify};

/// What the writer's WAL hook, the checkpoint task and
/// [`Database::truncate_wal`](crate::Database::truncate_wal) share, one per
/// [`Database`](crate::Database).
#[derive(Debug, Default)]
pub(crate) struct WalCheckpoints {
    /// The writer connection's auto-checkpoint threshold, in log frames, read
    /// before its hook replaces SQLite's; `0` (never) until then.
    threshold: AtomicI32,
    /// The write-ahead log's size limit (gl-297's `journal_size_limit`) as a log
    /// frame count, read from the writer connection; `0` (no cap) until then.
    /// Once a background pass leaves the log past it, [`run`] catches up on the
    /// writer so the log restarts under sustained writes (gl-2179).
    cap_frames: AtomicI64,
    /// Notified by a commit that leaves the log at or past `threshold`. One
    /// that comes while a checkpoint runs is kept, so the commits made meanwhile
    /// get one more pass.
    due: Notify,
    /// One checkpoint at a time: a pass of [`run`] or a truncation. SQLite
    /// answers a second checkpoint busy instead of waiting for the first, and a
    /// pool's acquire gives up after its timeout, which a checkpoint of a large
    /// database outlasts. This waits for as long as the checkpoint takes.
    pub(crate) turn: Mutex<()>,
}

impl WalCheckpoints {
    /// Moves `conn`'s automatic checkpoints to [`run`]: reads its
    /// `wal_autocheckpoint` threshold, then installs the WAL hook that, instead
    /// of checkpointing inside the commit, notifies the task. Called on every
    /// writer connection the pool opens.
    ///
    /// `self` must outlive the connection: the writer pool's connect callback
    /// owns it, and the pool outlives every connection it opens.
    pub(crate) async fn take_over(
        self: &Arc<Self>,
        conn: &mut sqlx::SqliteConnection,
    ) -> Result<(), sqlx::Error> {
        // Read first: once the hook is ours this pragma answers 0. The threshold
        // stays SQLite's compiled default (1,000 frames), the value Jellyfin also
        // leaves in place. Raising it would only make the log restart less often,
        // so the ~5 ms sync the first commit after each restart pays under
        // `synchronous=NORMAL` (writing the new log header) would fall on fewer
        // writes — a gain no client can see (it is one small write in about a
        // hundred). Against that, each checkpoint pass would then copy more at
        // once, risking the dirty-page burst that throttles the one writer in a
        // memory-limited container (gl-1249). Revisit if gl-1249's checkpoint
        // pacing lands. (gl-2180)
        let (threshold,): (i32,) = sqlx::query_as("PRAGMA wal_autocheckpoint")
            .fetch_one(&mut *conn)
            .await?;
        self.threshold.store(threshold, Ordering::Relaxed);
        // The log's size limit (gl-297's `journal_size_limit`) as a frame count,
        // so a background pass can tell when the log has outgrown it (gl-2179). A
        // WAL frame is the page plus a 24-byte header; the limit is a byte cap on
        // the file. SQLite's "no limit" (-1) stores 0 here, which means no cap.
        let (page_size,): (i64,) = sqlx::query_as("PRAGMA page_size")
            .fetch_one(&mut *conn)
            .await?;
        let (limit_bytes,): (i64,) = sqlx::query_as("PRAGMA journal_size_limit")
            .fetch_one(&mut *conn)
            .await?;
        let cap_frames = if limit_bytes > 0 {
            limit_bytes / (page_size + 24)
        } else {
            0
        };
        self.cap_frames.store(cap_frames, Ordering::Relaxed);
        let mut handle = conn.lock_handle().await?;
        // SAFETY: the handle is the open connection, locked to this thread for
        // the call. The context pointer is `self`, which the writer pool's
        // connect callback keeps alive for as long as the pool, and so this
        // connection, exists; SQLite only reads it from `committed`.
        unsafe {
            ffi::sqlite3_wal_hook(
                handle.as_raw_handle().as_ptr(),
                Some(committed),
                Arc::as_ptr(self).cast_mut().cast::<c_void>(),
            );
        }
        Ok(())
    }
}

/// The writer's WAL hook (`sqlite3_wal_hook`): SQLite calls it on the
/// connection's thread after each commit, with the frames now in the log. It
/// only notifies the checkpoint task where SQLite's own hook would have
/// checkpointed on the spot.
unsafe extern "C" fn committed(
    ctx: *mut c_void,
    _db: *mut ffi::sqlite3,
    _schema: *const c_char,
    frames: c_int,
) -> c_int {
    // SAFETY: `ctx` is the `WalCheckpoints` `take_over` registered, alive while
    // the connection is (see there); it is only read, through an atomic and
    // `Notify`, which are `Sync`.
    let checkpoints = unsafe { &*ctx.cast::<WalCheckpoints>() };
    let threshold = checkpoints.threshold.load(Ordering::Relaxed);
    if threshold > 0 && frames >= threshold {
        checkpoints.due.notify_one();
    }
    ffi::SQLITE_OK
}

/// Runs the checkpoints the writer's commits ask for, one at a time, until the
/// database closes. Each pass runs on `checkpointer`'s connection, off the
/// writer; when it leaves the log past the size limit it catches up on the
/// `writer` connection instead, so the log restarts (see `pass`).
///
/// A failure is retried by the next commit past the threshold. It is logged
/// once when checkpoints start failing, not once per commit.
pub(crate) async fn run(
    checkpointer: SqlitePool,
    writer: SqlitePool,
    checkpoints: Arc<WalCheckpoints>,
) {
    let mut closed = checkpointer.close_event();
    let mut failing = false;
    loop {
        tokio::select! {
            () = &mut closed => return,
            () = checkpoints.due.notified() => {}
        }
        let _turn = checkpoints.turn.lock().await;
        match pass(&checkpointer, &writer, &checkpoints).await {
            Ok(()) => failing = false,
            // Shutdown closes the writer before the checkpointer (`Database::close`).
            Err(_) if checkpointer.is_closed() || writer.is_closed() => return,
            Err(error) if failing => {
                tracing::debug!(%error, "WAL checkpoint still failing");
            }
            Err(error) => {
                failing = true;
                tracing::warn!(
                    %error,
                    "WAL checkpoint failed; the next commit past the threshold retries it"
                );
            }
        }
    }
}

/// One checkpoint pass on `checkpointer`'s connection, off the writer. When it
/// leaves the log past the size limit (`checkpoints.cap_frames`, gl-297's
/// `journal_size_limit` in frames), it runs a second `PASSIVE` pass on the
/// `writer` connection: SQLite allows one writer, so with that connection busy no
/// commit can append meanwhile, the pass folds the whole log back, and the next
/// write restarts the log and cuts the file back to the limit (gl-2179). Without
/// it a background pass never catches up under sustained writes — the writer
/// keeps appending while it copies — and the log grows without bound.
///
/// The catch-up is not free: a `PASSIVE` pass syncs the database file only once
/// it reaches the log's live end, which the off-writer passes never do while the
/// writer runs ahead, so the catch-up pays the deferred sync for the pages they
/// copied (up to about the cap), and writes queue behind it — the stall gl-1245
/// moved off the writer, now paid about once per cap instead of every 1,000
/// frames (gl-1249). `PASSIVE` never waits on a reader, so a reader still in the
/// log leaves the restart to a later write, as in stock SQLite. The caller holds
/// [`WalCheckpoints::turn`], which the catch-up shares with
/// [`Database::truncate_wal`](crate::Database::truncate_wal).
async fn pass(
    checkpointer: &SqlitePool,
    writer: &SqlitePool,
    checkpoints: &WalCheckpoints,
) -> Result<(), sqlx::Error> {
    // (busy, frames in the log, frames checkpointed)
    let (_busy, log, _checkpointed): (i64, i64, i64) =
        sqlx::query_as("PRAGMA wal_checkpoint(PASSIVE)")
            .fetch_one(checkpointer)
            .await?;
    let cap_frames = checkpoints.cap_frames.load(Ordering::Relaxed);
    if cap_frames > 0 && log > cap_frames {
        sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
            .execute(writer)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::{Database, SqliteTuning, sql};

    /// The checkpoint sequence number in the WAL file's header (offset 12,
    /// big-endian, SQLite's documented WAL format). It goes up each time the
    /// log restarts, which a commit only does once a checkpoint has folded the
    /// whole log back, so it shows whether anyone checkpointed, without
    /// running a checkpoint to look.
    fn log_restarts(dir: &std::path::Path) -> u32 {
        let mut header = [0_u8; 16];
        std::fs::File::open(dir.join("live.db-wal"))
            .and_then(|mut wal| wal.read_exact(&mut header))
            .expect("read the WAL header");
        u32::from_be_bytes([header[12], header[13], header[14], header[15]])
    }

    async fn file_db(dir: &std::path::Path) -> Database {
        tuned_db(dir, SqliteTuning::default()).await
    }

    async fn tuned_db(dir: &std::path::Path, tuning: SqliteTuning) -> Database {
        let url = format!("sqlite://{}", dir.join("live.db").display());
        let db = Database::connect_tuned(&url, Some(1), None, tuning)
            .await
            .expect("file connect");
        sql::query("CREATE TABLE filler (data BLOB)")
            .execute(db.writer())
            .await
            .expect("create");
        db
    }

    /// Commits about `frames` log frames through the writer, in 1 MiB rows.
    async fn write_frames(db: &Database, frames: usize) {
        for _ in 0..frames.div_ceil(256) {
            sql::query("INSERT INTO filler VALUES (randomblob(1048576))")
                .execute(db.writer())
                .await
                .expect("insert");
        }
    }

    async fn writer_threshold(db: &Database) -> i32 {
        let (threshold,): (i32,) = sql::query_as("PRAGMA wal_autocheckpoint")
            .fetch_one(db.writer())
            .await
            .expect("pragma");
        threshold
    }

    /// A commit past the threshold leaves the checkpoint to the task: with the
    /// task's connection taken, nobody checkpoints, however long the log
    /// grows. SQLite's own hook would have checkpointed inside the commit and
    /// restarted the log.
    #[tokio::test]
    async fn the_writer_never_checkpoints_inside_a_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = file_db(dir.path()).await;
        let parts = db.backend.sqlite().expect("SQLite");
        let held = parts
            .checkpointer
            .acquire()
            .await
            .expect("take the task's connection");
        let before = log_restarts(dir.path());
        write_frames(&db, 3_000).await;
        assert_eq!(
            log_restarts(dir.path()),
            before,
            "the writer checkpointed inside a commit"
        );
        drop(held);
        assert_eq!(
            writer_threshold(&db).await,
            0,
            "the writer runs no automatic checkpoint"
        );
    }

    /// The pool replaces a writer connection that closes (its lifetime or idle
    /// timeout ran out), and the new one hands its checkpoints over too.
    #[tokio::test]
    async fn a_reopened_writer_connection_hands_its_checkpoints_over_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = file_db(dir.path()).await;
        let writer = db.sqlite_writer().expect("SQLite");
        let mut first = writer.acquire().await.expect("the writer");
        sqlx::query("CREATE TEMP TABLE first_connection (x)")
            .execute(&mut *first)
            .await
            .expect("mark the connection");
        first.close().await.expect("close it");

        let mut second = writer.acquire().await.expect("a new writer");
        let (marks,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM temp.sqlite_master WHERE name = 'first_connection'",
        )
        .fetch_one(&mut *second)
        .await
        .expect("look for the mark");
        assert_eq!(marks, 0, "a new connection, not the first one");
        drop(second);
        assert_eq!(writer_threshold(&db).await, 0);
    }

    /// Given its connection, the task checkpoints the log the commits woke it
    /// for, and the next commit restarts it.
    #[tokio::test]
    async fn the_task_checkpoints_once_the_log_passes_the_threshold() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = file_db(dir.path()).await;
        let parts = db.backend.sqlite().expect("SQLite");
        let before = log_restarts(dir.path());
        write_frames(&db, 1_500).await;
        let restarted = tokio::time::timeout(Duration::from_secs(10), async {
            while log_restarts(dir.path()) == before {
                tokio::time::sleep(Duration::from_millis(20)).await;
                // Between checkpoints, so the commit can find the whole log
                // folded back, which is when it restarts the log.
                let _between = parts.checkpoints.turn.lock().await;
                sql::query("INSERT INTO filler VALUES (1)")
                    .execute(db.writer())
                    .await
                    .expect("insert");
            }
        })
        .await;
        assert!(restarted.is_ok(), "no checkpoint ran in the background");
    }

    /// A burst takes the log past its size limit, and a checkpoint leaves the
    /// file as long as it was. The first commit after that starts the log over
    /// and cuts the file back to the limit (gl-297).
    #[tokio::test]
    async fn the_log_is_cut_back_to_its_limit_when_it_starts_over() {
        const MIB: u64 = 1024 * 1024;
        let dir = tempfile::tempdir().expect("tempdir");
        let tuning = SqliteTuning {
            journal_size_limit_mib: 1,
            ..SqliteTuning::default()
        };
        let db = tuned_db(dir.path(), tuning).await;
        let parts = db.backend.sqlite().expect("SQLite");
        let log = || {
            std::fs::metadata(dir.path().join("live.db-wal"))
                .expect("the WAL")
                .len()
        };
        // The task checkpoints nothing meanwhile, so only this test does.
        let _turn = parts.checkpoints.turn.lock().await;

        write_frames(&db, 1_024).await;
        let burst = log();
        assert!(burst > 4 * MIB, "the burst goes past the limit: {burst}");
        sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
            .execute(&parts.checkpointer)
            .await
            .expect("checkpoint");
        assert_eq!(log(), burst, "a checkpoint does not shorten the file");

        sql::query("INSERT INTO filler VALUES (1)")
            .execute(db.writer())
            .await
            .expect("insert");
        assert_eq!(log(), MIB, "the log kept the size of the burst");
    }

    /// A pass that leaves the log past the size limit catches up on the writer
    /// connection, so it queues behind a write in progress instead of running
    /// only on the checkpointer: with the one writer busy no commit can append,
    /// which is what lets the log restart under sustained writes (gl-2179).
    #[tokio::test]
    async fn a_pass_past_the_cap_catches_up_on_the_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tuning = SqliteTuning {
            journal_size_limit_mib: 1,
            ..SqliteTuning::default()
        };
        let db = tuned_db(dir.path(), tuning).await;
        let parts = db.backend.sqlite().expect("SQLite");
        // A burst past the 1 MiB cap but below the 1,000-frame threshold, so the
        // background task stays idle and only this pass checkpoints.
        write_frames(&db, 512).await;

        // Hold the writer connection, as a write in progress would.
        let write = db.writer().acquire().await.expect("a write in progress");
        let checkpointer = parts.checkpointer.clone();
        let writer = db.sqlite_writer().expect("writer").clone();
        let checkpoints = std::sync::Arc::clone(&parts.checkpoints);
        let mut catch_up =
            tokio::spawn(async move { super::pass(&checkpointer, &writer, &checkpoints).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut catch_up)
                .await
                .is_err(),
            "the catch-up did not wait for the writer connection"
        );
        drop(write);
        catch_up.await.expect("join").expect("pass");
    }

    /// A pass under the size limit is the background pass alone: it never reaches
    /// for the writer, so a write in progress does not hold it up (gl-2179).
    #[tokio::test]
    async fn a_pass_under_the_cap_leaves_the_writer_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = file_db(dir.path()).await; // the default 128 MiB cap
        write_frames(&db, 300).await; // far under the cap
        let parts = db.backend.sqlite().expect("SQLite");

        let write = db.writer().acquire().await.expect("hold the writer");
        let done = tokio::time::timeout(
            Duration::from_secs(5),
            super::pass(
                &parts.checkpointer,
                db.sqlite_writer().expect("writer"),
                &parts.checkpoints,
            ),
        )
        .await;
        drop(write);
        done.expect("the pass reached for the writer under the cap")
            .expect("pass");
    }

    /// `take_over` reads the log's size limit (gl-297) as a frame count — the
    /// value [`run`] compares each pass's log against (gl-2179). A WAL frame is
    /// the page plus a 24-byte header.
    #[tokio::test]
    async fn the_size_limit_is_read_as_a_frame_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tuning = SqliteTuning {
            journal_size_limit_mib: 8,
            ..SqliteTuning::default()
        };
        let db = tuned_db(dir.path(), tuning).await;
        let parts = db.backend.sqlite().expect("SQLite");
        let (page_size,): (i64,) = sql::query_as("PRAGMA page_size")
            .fetch_one(db.writer())
            .await
            .expect("page_size");
        let cap = parts
            .checkpoints
            .cap_frames
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(cap, 8 * 1024 * 1024 / (page_size + 24), "the cap in frames");
    }

    /// The optimization task's truncating checkpoint takes the checkpoint turn,
    /// so it waits for a running checkpoint, however long, instead of failing
    /// busy against it, then empties the log.
    #[tokio::test]
    async fn truncating_waits_for_a_running_checkpoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = file_db(dir.path()).await;
        write_frames(&db, 300).await;

        let parts = db.backend.sqlite().expect("SQLite");
        let running = parts.checkpoints.turn.lock().await;
        let mut truncate = tokio::spawn({
            let db = db.clone();
            async move { db.truncate_wal().await }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut truncate)
                .await
                .is_err(),
            "the truncation waits for the running checkpoint"
        );
        drop(running);
        truncate.await.expect("join").expect("truncate");
        let log = std::fs::metadata(dir.path().join("live.db-wal")).expect("the WAL");
        assert_eq!(log.len(), 0, "the log is empty");
    }

    /// The truncation runs on the writer, so writes queue behind it in the pool
    /// instead of failing busy inside SQLite.
    #[tokio::test]
    async fn truncating_runs_on_the_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = file_db(dir.path()).await;
        write_frames(&db, 300).await;

        let write = db.writer().acquire().await.expect("a write in progress");
        let mut truncate = tokio::spawn({
            let db = db.clone();
            async move { db.truncate_wal().await }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut truncate)
                .await
                .is_err(),
            "the truncation queues behind the write"
        );
        drop(write);
        truncate.await.expect("join").expect("truncate");
        let log = std::fs::metadata(dir.path().join("live.db-wal")).expect("the WAL");
        assert_eq!(log.len(), 0, "the log is empty");
    }

    /// Closing the handle closes the task's connection and ends the task, so no
    /// checkpoint of the previous handle can land on a database restored after
    /// it.
    #[tokio::test]
    async fn close_ends_the_checkpoint_task() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = file_db(dir.path()).await;
        write_frames(&db, 1_500).await;
        let parts = db.backend.sqlite().expect("SQLite");
        let holders = Arc::strong_count(&parts.checkpoints);
        db.close().await;
        assert!(parts.checkpointer.is_closed());
        // The task's own reference is the one that goes.
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&parts.checkpoints) == holders {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(ended.is_ok(), "the checkpoint task outlived close");
    }
}
