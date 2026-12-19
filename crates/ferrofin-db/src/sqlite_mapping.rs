//! A SQLite VFS that keeps a database's memory mapping when another connection
//! commits.
//!
//! Every connection maps the whole database file (`mmap_size`). When a
//! connection starts a read and finds that the WAL changed since its last one,
//! SQLite's pager asks the VFS to drop the mapping (`xUnfetch(file, 0, NULL)`),
//! and the unix VFS unmaps the file. The next page read maps it again, and
//! every page after that is a new page fault. So one commit, a playback
//! progress report for one, made each reader connection unmap everything it
//! had touched and fault its way back in. On the benchmark's 169 MiB database
//! the two reads that follow `PlaybackInfo`'s insert took 1.8 to 2.4 ms each
//! in the screen mix, against 0.1 ms without a write before them.
//!
//! SQLite asks because POSIX does not say what a mapping holds once its file
//! was truncated, and another connection may have done that. Linux behaves in
//! one way, for a file whose pages are in this host's page cache: a shared
//! mapping shows the file's current pages, whatever was truncated or extended
//! since, and only a page past the end of the file faults. WAL mode with
//! `mmap_size` already depends on both. The passive checkpoint that follows a
//! commit rewrites the database file, and may truncate it, without changing
//! the WAL index header, which is all a reader compares, so every reader
//! keeps its mapping across it: a reader asks for no page past its snapshot's
//! size, and a checkpoint truncates the file only to the size every open
//! snapshot has. (A restart or truncate checkpoint does change the header, and
//! reaches this VFS as a request, like a commit.) A connection outside WAL
//! mode gets the request when the file's change counter moved, and the same
//! holds for it.
//!
//! What a kept mapping cannot do is follow the file's size. So this VFS keeps
//! the mapping only while the file is the size it was at the previous request,
//! and passes the request on otherwise: the next read then maps the file at
//! its new size, as before. That check keeps the mapping as large as the
//! file; it is not what makes a kept mapping safe to read. A file that changed
//! size and back between two requests leaves a mapping of another size, the
//! state a checkpoint leaves in stock SQLite: pages past the mapping are read
//! with `pread`, and no page past the file is asked for. The mapping is
//! read-only (the bundled SQLite is built without `SQLITE_MMAP_READWRITE`).
//!
//! The VFS is the default one with that one method of its database files
//! replaced; every other call runs the default VFS's own code. Linux only:
//! elsewhere connections keep the default VFS.

use std::ffi::{CStr, c_int, c_void};
use std::sync::OnceLock;

use libsqlite3_sys as ffi;

/// The name the VFS is registered under.
const VFS_NAME: &CStr = c"ferrofin-keep-mapping";

/// The default VFS, which opens every file; set by [`register`].
static DEFAULT_VFS: OnceLock<DefaultVfs> = OnceLock::new();

/// The method table of the default VFS's database files beside this module's
/// copy of it; set when the first database file opens.
static METHODS: OnceLock<Methods> = OnceLock::new();

/// How many requests to drop a mapping were answered by keeping it.
#[cfg(test)]
static KEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The default VFS and the size of its file objects, rounded up to where this
/// VFS keeps its own eight bytes behind them.
struct DefaultVfs {
    vfs: *mut ffi::sqlite3_vfs,
    seen_size_offset: usize,
}

// SAFETY: SQLite never frees or moves a registered VFS, and `open` only reads it.
unsafe impl Send for DefaultVfs {}
// SAFETY: as above.
unsafe impl Sync for DefaultVfs {}

/// See [`METHODS`].
struct Methods {
    default: *const ffi::sqlite3_io_methods,
    patched: ffi::sqlite3_io_methods,
}

// SAFETY: `default` points at a method table SQLite keeps in static storage.
unsafe impl Send for Methods {}
// SAFETY: as above.
unsafe impl Sync for Methods {}

/// Registers the VFS. Called once, from [`init_sqlite`](crate::init_sqlite).
/// When it cannot, connections keep the default VFS ([`vfs_name`]).
pub(crate) fn register() {
    if let Err(reason) = try_register() {
        tracing::warn!(
            reason,
            "the VFS that keeps database mappings is not registered; every commit makes the \
             other connections map the database again"
        );
    }
}

/// [`register`], with why it could not.
fn try_register() -> Result<(), String> {
    // SAFETY: with no name `sqlite3_vfs_find` returns the default VFS, which
    // lives as long as the process, or null. The copy registered below is
    // leaked, so it lives as long too, and its name is a `'static` C string.
    let rc = unsafe {
        let default_vfs = ffi::sqlite3_vfs_find(std::ptr::null());
        let default = default_vfs.as_ref().ok_or("SQLite has no default VFS")?;
        let seen_size_offset = usize::try_from(default.szOsFile)
            .map_err(|e| e.to_string())?
            .next_multiple_of(align_of::<i64>());
        let vfs = Box::leak(Box::new(ffi::sqlite3_vfs {
            szOsFile: c_int::try_from(seen_size_offset + size_of::<i64>())
                .map_err(|e| e.to_string())?,
            pNext: std::ptr::null_mut(),
            zName: VFS_NAME.as_ptr(),
            xOpen: Some(open),
            ..*default
        }));
        // Before the VFS has a name anyone can open a file through.
        let _ = DEFAULT_VFS.set(DefaultVfs {
            vfs: default_vfs,
            seen_size_offset,
        });
        ffi::sqlite3_vfs_register(vfs, 0)
    };
    if rc == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(format!("sqlite3_vfs_register returned {rc}"))
    }
}

/// The VFS's name for `SqliteConnectOptions::vfs`, or `None` when
/// [`register`] did not register it.
pub(crate) fn vfs_name() -> Option<&'static str> {
    // SAFETY: a null result is the only other answer, and it is checked.
    if unsafe { ffi::sqlite3_vfs_find(VFS_NAME.as_ptr()) }.is_null() {
        return None;
    }
    VFS_NAME.to_str().ok()
}

/// `xOpen`: the default VFS opens the file, and a database file then gets
/// [`METHODS`]' copy of its method table.
unsafe extern "C" fn open(
    _vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    let Some(default_vfs) = DEFAULT_VFS.get() else {
        return ffi::SQLITE_ERROR;
    };
    // SAFETY: SQLite passes `xOpen` valid arguments and a `file` of this VFS's
    // `szOsFile` bytes: the default VFS's file object, which its `xOpen` fills
    // in, and room for an `i64` at `seen_size_offset`. A method table SQLite
    // hands out is in static storage.
    unsafe {
        let Some(default_open) = (*default_vfs.vfs).xOpen else {
            return ffi::SQLITE_ERROR;
        };
        let rc = default_open(default_vfs.vfs, name, file, flags, out_flags);
        if rc != ffi::SQLITE_OK || flags & ffi::SQLITE_OPEN_MAIN_DB == 0 {
            return rc;
        }
        // Tables before version 3 have no `xUnfetch`.
        let Some(default) = (*file).pMethods.as_ref().filter(|m| m.iVersion >= 3) else {
            return rc;
        };
        let methods = METHODS.get_or_init(|| Methods {
            default,
            patched: ffi::sqlite3_io_methods {
                xUnfetch: Some(unfetch),
                ..*default
            },
        });
        // A file with another table (another locking style) keeps it.
        if std::ptr::eq(methods.default, default) {
            seen_size(default_vfs, file).write_unaligned(-1);
            (*file).pMethods = &raw const methods.patched;
        }
        rc
    }
}

/// Where a file with the patched method table keeps the size its database
/// file had at the last request to drop the mapping; `-1` before the first.
///
/// # Safety
/// `file` was opened by [`open`], which gave it the patched table.
unsafe fn seen_size(default_vfs: &DefaultVfs, file: *mut ffi::sqlite3_file) -> *mut i64 {
    // SAFETY: `open` only patches a file SQLite allocated with this VFS's
    // `szOsFile`, which ends with these eight bytes.
    unsafe { file.cast::<u8>().add(default_vfs.seen_size_offset).cast() }
}

/// `xUnfetch`: releases one page as the default VFS does, and answers a
/// request to drop the whole mapping (`page` null) by keeping it while the
/// file's size is what it was at the previous request.
unsafe extern "C" fn unfetch(
    file: *mut ffi::sqlite3_file,
    offset: i64,
    page: *mut c_void,
) -> c_int {
    let Some(methods) = METHODS.get() else {
        return ffi::SQLITE_ERROR;
    };
    // SAFETY: SQLite only calls this through the patched table, so `file` is
    // one `open` set up, and `default` is the table its other methods are in.
    unsafe {
        let default = &*methods.default;
        if page.is_null()
            && let Some(default_vfs) = DEFAULT_VFS.get()
        {
            let mut size = -1;
            if default
                .xFileSize
                .is_none_or(|f| f(file, &raw mut size) != ffi::SQLITE_OK)
            {
                size = -1;
            }
            let seen = seen_size(default_vfs, file);
            if size >= 0 && size == seen.read_unaligned() {
                #[cfg(test)]
                KEPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return ffi::SQLITE_OK;
            }
            seen.write_unaligned(size);
        }
        default
            .xUnfetch
            .map_or(ffi::SQLITE_OK, |f| f(file, offset, page))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use sqlx::ConnectOptions;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteJournalMode};

    use super::*;

    /// Runs `sql` on `conn`.
    async fn run(conn: &mut SqliteConnection, sql: &'static str) {
        sqlx::query(sql).execute(conn).await.expect(sql);
    }

    /// The row count and the summed body length `conn` reads: every page.
    async fn rows(conn: &mut SqliteConnection) -> (i64, i64) {
        sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(LENGTH(body)), 0) FROM t")
            .fetch_one(conn)
            .await
            .expect("rows")
    }

    /// The file size the VFS recorded for `conn` at its last request to drop
    /// the mapping.
    async fn seen(conn: &mut SqliteConnection) -> i64 {
        let mut handle = conn.lock_handle().await.expect("handle");
        let mut file: *mut ffi::sqlite3_file = std::ptr::null_mut();
        // SAFETY: the handle is locked for this call, and `FILE_POINTER`
        // stores the main database's file object, which `open` patched.
        unsafe {
            let rc = ffi::sqlite3_file_control(
                handle.as_raw_handle().as_ptr(),
                c"main".as_ptr(),
                ffi::SQLITE_FCNTL_FILE_POINTER,
                (&raw mut file).cast(),
            );
            assert_eq!(rc, ffi::SQLITE_OK);
            seen_size(DEFAULT_VFS.get().expect("registered"), file).read_unaligned()
        }
    }

    #[tokio::test]
    async fn a_reader_keeps_its_mapping_across_commits_and_follows_the_file_size() {
        crate::init_sqlite();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("mapped.db");
        let size = || i64::try_from(std::fs::metadata(&path).expect("metadata").len()).unwrap();
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .pragma("mmap_size", "1073741824")
            .vfs(vfs_name().expect("the VFS is registered"));
        let mut writer = options.connect().await.expect("writer");
        let mut reader = options.connect().await.expect("reader");
        run(
            &mut writer,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)",
        )
        .await;
        run(
            &mut writer,
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000) \
             INSERT INTO t SELECT i, hex(zeroblob(500)) FROM n",
        )
        .await;
        run(&mut writer, "PRAGMA wal_checkpoint(TRUNCATE)").await;
        assert_eq!(rows(&mut reader).await, (2000, 2_000_000));
        assert_eq!(seen(&mut reader).await, size());

        // A commit that leaves the file's size alone: the mapping stays, and
        // once a checkpoint has written the page into the file, the reader
        // sees the new row through it.
        let kept = KEPT.load(Ordering::Relaxed);
        run(&mut writer, "UPDATE t SET body = 'x' WHERE id = 1000").await;
        assert_eq!(rows(&mut reader).await, (2000, 1_999_001));
        assert!(
            KEPT.load(Ordering::Relaxed) > kept,
            "the mapping was dropped"
        );
        run(&mut writer, "PRAGMA wal_checkpoint(PASSIVE)").await;
        assert_eq!(rows(&mut reader).await, (2000, 1_999_001));

        // The file grows: the request goes through, so the reader maps the
        // file again at its new size.
        let before = size();
        run(
            &mut writer,
            "INSERT INTO t SELECT id + 2000, hex(zeroblob(500)) FROM t",
        )
        .await;
        run(&mut writer, "PRAGMA wal_checkpoint(PASSIVE)").await;
        assert!(size() > before, "the file did not grow");
        assert_eq!(rows(&mut reader).await, (4000, 3_999_001));
        assert_eq!(seen(&mut reader).await, size());

        // The file shrinks under a mapping that was larger: the same.
        let before = size();
        run(&mut writer, "DELETE FROM t WHERE id > 100").await;
        run(&mut writer, "VACUUM").await;
        run(&mut writer, "PRAGMA wal_checkpoint(TRUNCATE)").await;
        assert!(size() < before, "the file did not shrink");
        assert_eq!(rows(&mut reader).await, (100, 100_000));
        assert_eq!(seen(&mut reader).await, size());

        // And the new mapping is kept in its turn.
        let kept = KEPT.load(Ordering::Relaxed);
        run(&mut writer, "UPDATE t SET body = 'y' WHERE id = 1").await;
        assert_eq!(rows(&mut reader).await, (100, 99_001));
        assert!(
            KEPT.load(Ordering::Relaxed) > kept,
            "the mapping was dropped"
        );
    }

    /// [`Database`](crate::Database)'s own connections open through the VFS.
    #[tokio::test]
    async fn the_databases_connections_keep_their_mappings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}", dir.path().join("wired.db").display());
        let db = crate::Database::connect_sized(&url, Some(1))
            .await
            .expect("connect");
        let kept = KEPT.load(Ordering::Relaxed);
        // One reader connection: its first request records the size, and a
        // checkpoint may move the size once more.
        for round in ["1", "2", "3", "4"] {
            db.meta_set("round", round).await.expect("write");
            let read = db.meta_get("round").await.expect("read");
            assert_eq!(read.as_deref(), Some(round));
        }
        assert!(
            KEPT.load(Ordering::Relaxed) > kept,
            "the pools do not use the VFS"
        );
    }
}
