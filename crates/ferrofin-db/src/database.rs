//! The [`Database`] handle: its connection pools and what opens them.

use std::str::FromStr;
use std::sync::Arc;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::entities::display_preferences::HomeSectionEntity;
use crate::error::{DbError, Result};
use crate::postgres::{PostgresPools, PostgresSettings};
use crate::sql::{self, Pool};

/// The bundled initial-schema migration set (`./migrations`).
///
/// `sqlx::migrate!()` reads the directory at **compile time**, so building
/// this crate needs no live database or `DATABASE_URL`.
///
/// A migration runs while the previous version can still be writing the same
/// database: read "Migrations and one-shot repairs" in `CONTRIBUTING.md` before
/// adding one.
pub(crate) static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// The version of the last migration in this build's chain: a database
/// migrated past it was written by a newer build, and this one cannot open it
/// (`MIGRATOR.run` refuses applied versions it does not know).
#[must_use]
pub fn schema_head() -> i64 {
    MIGRATOR
        .iter()
        .last()
        .map_or(0, |migration| migration.version)
}

/// The `FerrofinMeta` key holding the build (its `git describe`, the
/// server's version) of the last start that got through its start-time
/// conversions and imports ([`Database::record_started`]). The export
/// refuses a database that records another build, so a data directory is
/// exported only as this version's start left it (gl-1910).
///
/// shortcut: a build stamped with no version (no `FERROFIN_GIT_DESCRIBE` and
/// no `.git`, such as a plain `docker build .`) reports the crate's
/// placeholder version, and a local build keeps the describe of the commit it
/// was first built at, so two such builds can record the same and only the
/// migration head tells them apart; release builds are always stamped. Stamp
/// every build, or record a hash of the binary, if an unstamped build ever
/// has to export.
pub const STARTED_KEY: &str = "started_by";

/// How long the health check waits for PostgreSQL to answer. Kubernetes gives up
/// a probe of the chart after 5 seconds, and a server in the same network answers
/// in milliseconds. Without it a server that hangs would hold the check for the
/// reader pool's 30 seconds.
///
/// FLAGGED as a candidate setting: 1 to 4 seconds, default 3.
const HEALTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// A `BaseItems` row projected down to what the inherited-images walk and
/// the Episode/Season/Audio parent blocks of the DTO service read off a
/// parent: its kind, the three ids the walk follows, the album-artist name
/// a `MusicAlbum` resolves its artist by, the path the collection-folder
/// fallback matches on, and the two loudness columns behind
/// `AlbumNormalizationGain`.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct ImageParentRow {
    /// The row's `Guid` primary key, hyphenated (`Id`).
    pub id: String,
    /// The stored CLR type name (`Type`).
    #[sqlx(rename = "Type")]
    pub type_: String,
    /// `ParentId`, if any.
    pub parent_id: Option<String>,
    /// `OwnerId`, if any.
    pub owner_id: Option<String>,
    /// `SeriesId`, if any (a season's display parent; the zero GUID reads as `None`).
    #[sqlx(try_from = "crate::entities::unset::NonNilGuid")]
    pub series_id: Option<String>,
    /// `SeasonId`, if any (an episode's display parent; the zero GUID reads as `None`).
    #[sqlx(try_from = "crate::entities::unset::NonNilGuid")]
    pub season_id: Option<String>,
    /// The pipe-joined album artists (`AlbumArtists`), if any.
    pub album_artists: Option<String>,
    /// The on-disk path (`Path`), if any.
    pub path: Option<String>,
    /// The integrated loudness in LUFS (`LUFS`), if measured (a non-finite
    /// value reads as `None`).
    #[sqlx(rename = "LUFS", try_from = "crate::entities::finite_real::FiniteReal")]
    pub lufs: Option<f64>,
    /// The stored normalization gain (`NormalizationGain`), if any (a
    /// non-finite one reads as `None`).
    #[sqlx(try_from = "crate::entities::finite_real::FiniteReal")]
    pub normalization_gain: Option<f64>,
}

/// A handle to Ferrofin's database, wrapping its connection pools: a
/// multi-connection **reader** pool ([`Database::pool`]), a single-connection
/// **writer** pool ([`Database::writer`]), a per-key **configuration** pool
/// and, on PostgreSQL, a **coordination** pool for row-locked HA heartbeats and
/// fenced writes. SQLite adds private one-connection pools for
/// [`Database::snapshot_to`] and for the WAL checkpoints, which a background
/// task runs so that no commit on the writer waits for one.
///
/// SQLite under WAL serves many concurrent readers but exactly one writer at a
/// time. Funnelling every write through a 1-connection pool turns would-be
/// `SQLITE_BUSY`/busy-timeout collisions between writers into orderly async
/// queueing at the app layer, and keeps a stalled write from occupying one of
/// the reader slots the request path depends on (the standard
/// dedicated-writer SQLite pattern). On PostgreSQL the writer is one connection
/// too: the code is written for writes that never interleave.
///
/// Cheaply cloneable — the inner [`Pool`]s are reference-counted, so clones
/// share the same underlying pools.
#[derive(Debug, Clone)]
pub struct Database {
    pool: Pool,
    writer: Pool,
    /// Per-key configuration writes, on their own pool so one held key never
    /// occupies the single writer connection. On SQLite it is the writer pool.
    config: Pool,
    /// HA lease/ownership/presence heartbeats and fenced writes, on their own
    /// pool so a long writer transaction cannot block them past their lease
    /// TTL. On SQLite it is the writer pool, which already serialises writes.
    coord: Pool,
    pub(crate) backend: BackendParts,
    /// One snapshot or one vacuum-and-checkpoint pass at a time
    /// ([`Database::try_maintenance_turn`]), shared by every clone.
    maintenance: Arc<tokio::sync::Mutex<()>>,
    /// The cross-request caches of policy and library rows and of whether a tuner host exists
    /// ([`crate::row_cache`]), shared by every clone.
    rows: Arc<crate::row_cache::RowCache>,
    /// Where committed invalidations are announced beyond this process
    /// ([`crate::invalidation`]); `None` in a single process, so the local
    /// clears stay the whole behaviour.
    invalidation: Arc<std::sync::RwLock<Option<Arc<dyn crate::invalidation::InvalidationSink>>>>,
}

/// What only one backend has, in that backend's arm, so that nothing reaches it
/// through a handle to another.
#[derive(Debug, Clone)]
pub(crate) enum BackendParts {
    /// SQLite's.
    Sqlite(SqliteParts),
    /// PostgreSQL has nothing besides its pools.
    Postgres,
}

impl BackendParts {
    /// SQLite's parts.
    ///
    /// # Errors
    /// Returns [`DbError::SqliteOnly`] on another backend.
    pub(crate) fn sqlite(&self) -> Result<&SqliteParts> {
        match self {
            Self::Sqlite(parts) => Ok(parts),
            Self::Postgres => Err(DbError::SqliteOnly),
        }
    }
}

/// What a [`Database`] on SQLite has besides its reader/writer pools.
#[derive(Debug, Clone)]
pub(crate) struct SqliteParts {
    /// One connection, opened on first use, for [`Database::snapshot_to`], so
    /// a long `VACUUM INTO` holds neither the writer nor a reader slot and
    /// [`Database::close`] still waits for it.
    snapshotter: SqlitePool,
    /// One connection, opened on first use, for the WAL checkpoints the
    /// writer's commits leave to [`crate::wal_checkpoints::run`], so no write
    /// waits on a checkpoint's syncs.
    pub(crate) checkpointer: SqlitePool,
    /// What the writer's WAL hook, the checkpoint task and
    /// [`Database::truncate_wal`] share.
    pub(crate) checkpoints: Arc<crate::wal_checkpoints::WalCheckpoints>,
    /// The on-disk database file, when file-backed (`None` for in-memory).
    /// Lets [`Database::run_migrations`] snapshot the file before a
    /// table-rebuild migration.
    file_path: Option<std::path::PathBuf>,
    /// For an in-memory handle, one open connection held for the handle's
    /// lifetime (`None` when file-backed). The named shared-cache in-memory
    /// database exists only while a connection to it is open, so this keeps the
    /// schema alive when a pooled connection is closed and replaced. Never
    /// queried.
    _mem_keeper: Option<Arc<tokio::sync::Mutex<sqlx::sqlite::SqliteConnection>>>,
}

/// What an operator may tune on SQLite, in the units of its settings. PostgreSQL
/// has neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqliteTuning {
    /// The size, in MiB, a longer write-ahead log is cut back to when it starts
    /// over (`PRAGMA journal_size_limit`). It also roughly bounds the log's
    /// growth: once a background checkpoint leaves the log past this size, the
    /// checkpoint task catches up on the writer so the log restarts (gl-2179, see
    /// `wal_checkpoints`). The log starts over only at a commit that finds all of
    /// it checkpointed and no longer read, so it can still pass this size while a
    /// long-lived reader holds the log open, or within one large transaction
    /// (a scan batch, a migration) that cannot restart mid-way.
    pub journal_size_limit_mib: u32,
    /// How many seconds a statement waits for a lock another connection or
    /// program holds before it fails with `SQLITE_BUSY`.
    pub busy_timeout_secs: u32,
}

impl Default for SqliteTuning {
    /// Jellyfin's `journal_size_limit`, 128 MiB, and 30 seconds (owner decisions,
    /// gl-297). At 5 seconds a vacuum outlasted the wait and failed every request
    /// in flight, a playback's among them.
    fn default() -> Self {
        Self {
            journal_size_limit_mib: 128,
            busy_timeout_secs: 30,
        }
    }
}

/// Per-process counter for the unique in-memory database names
/// [`Database::connect_in_memory`] builds.
static IN_MEMORY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many prepared statements a connection keeps for the setting `configured`.
fn statement_cache_capacity(configured: Option<u32>) -> usize {
    configured
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_STATEMENT_CACHE_CAPACITY)
}

/// The SQLite writer pool's options: one connection, which hands its automatic
/// checkpoints to `checkpoints`' task, and whose every acquire (of a new
/// connection or an idle one) and release `holds` records for
/// [`crate::writer_holds::watch`].
pub(crate) fn writer_pool_options(
    checkpoints: &Arc<crate::wal_checkpoints::WalCheckpoints>,
    holds: &Arc<crate::writer_holds::WriterHolds>,
) -> SqlitePoolOptions {
    // The callbacks own `checkpoints` and `holds` for the pool's life, which
    // is what keeps the WAL hook's context alive under every connection.
    let take_over = Arc::clone(checkpoints);
    let (connected, acquired, released) = (Arc::clone(holds), Arc::clone(holds), Arc::clone(holds));
    SqlitePoolOptions::new()
        .max_connections(1)
        // As on the reader pool (`Database::connect_with`).
        .test_before_acquire(false)
        .after_connect(move |conn, _| {
            let checkpoints = Arc::clone(&take_over);
            let holds = Arc::clone(&connected);
            Box::pin(async move {
                checkpoints.take_over(conn).await?;
                holds.acquired();
                Ok(())
            })
        })
        .before_acquire(move |_, _| {
            acquired.acquired();
            Box::pin(std::future::ready(Ok(true)))
        })
        .after_release(move |_, _| {
            released.released();
            Box::pin(std::future::ready(Ok(true)))
        })
}

impl Database {
    /// Opens a pool against the SQLite database at `url`, creating the file if
    /// it does not exist.
    ///
    /// The connection is configured for server workloads: **WAL** journal
    /// mode, `NORMAL` synchronous, busy-timeout, and enforced foreign keys.
    /// Call [`Database::run_migrations`] afterwards to apply the schema.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the URL is invalid or
    /// the pool cannot be opened.
    pub async fn connect(url: &str) -> Result<Self> {
        Self::connect_sized(url, None).await
    }

    /// [`Database::connect_tuned`] with the default statement cache
    /// ([`DEFAULT_STATEMENT_CACHE_CAPACITY`]) and [`SqliteTuning`].
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the URL is invalid or
    /// the pool cannot be opened.
    pub async fn connect_sized(url: &str, pool_size: Option<u32>) -> Result<Self> {
        Self::connect_tuned(url, pool_size, None, SqliteTuning::default()).await
    }

    /// [`Database::connect`] with an explicit pool size, statement cache and
    /// [`SqliteTuning`], which every connection gets: a reader, the writer, the
    /// migrations', the snapshots' and the checkpoints'.
    ///
    /// `pool_size` `Some(n)` pins the pool at exactly `n` connections; `None`
    /// uses the sizing formula (`default_pool_size`). `statement_cache` is
    /// how many prepared statements each connection keeps, reader and writer
    /// pools alike; `None` keeps [`DEFAULT_STATEMENT_CACHE_CAPACITY`]. The
    /// composition root resolves its config layers (`FERROFIN_DB_POOL` /
    /// `db_pool`, `FERROFIN_DB_STATEMENT_CACHE` / `db_statement_cache`,
    /// `FERROFIN_DB_JOURNAL_SIZE_LIMIT_MIB` / `db_journal_size_limit_mib`,
    /// `FERROFIN_DB_BUSY_TIMEOUT_SECS` / `db_busy_timeout_secs`) into these
    /// parameters — this crate does not read the environment.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the URL is invalid or
    /// the pool cannot be opened.
    pub async fn connect_tuned(
        url: &str,
        pool_size: Option<u32>,
        statement_cache: Option<u32>,
        tuning: SqliteTuning,
    ) -> Result<Self> {
        // Readers wait as long as the writer: WAL readers normally never
        // block on it, but VACUUM / wal_checkpoint(TRUNCATE) take
        // EXCLUSIVE locks — a 5s reader timeout turned a long vacuum into hard
        // SQLITE_BUSY failures for every in-flight request (a real
        // mid-playback black-screen). The maintenance task now also skips the
        // vacuum during playback; the long timeout is the second seatbelt.
        init_sqlite();
        // Every connection below is opened with these.
        let options = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(
                tuning.busy_timeout_secs.into(),
            ))
            .pragma("mmap_size", MMAP_SIZE_BYTES.to_string())
            .pragma(
                "journal_size_limit",
                (u64::from(tuning.journal_size_limit_mib) * 1024 * 1024).to_string(),
            )
            .foreign_keys(true)
            .statement_cache_capacity(statement_cache_capacity(statement_cache));
        // Linux: a commit no longer makes every other connection unmap the
        // database (`sqlite_mapping`).
        #[cfg(target_os = "linux")]
        let options = match crate::sqlite_mapping::vfs_name() {
            Some(vfs) => options.vfs(vfs),
            None => options,
        };
        let file_path = url
            .strip_prefix("sqlite://")
            .or_else(|| url.strip_prefix("sqlite:"))
            .filter(|p| !p.is_empty() && *p != ":memory:")
            .map(std::path::PathBuf::from);
        // Apply migrations on a dedicated throwaway connection BEFORE the
        // pools open, with foreign keys DISABLED.
        //
        // Two reasons this connection is special:
        //  1. A pooled connection that spans a table-rebuild migration
        //     (0007 rebuilds `Users`/`BaseItems`) keeps stale column metadata
        //     and mis-decodes `SELECT *` by position afterwards.
        //  2. `foreign_keys = OFF` is LOAD-BEARING. A table rebuild drops the
        //     parent table; SQLite's implicit row-delete on `DROP TABLE` fires
        //     `ON DELETE CASCADE` on every child (Permissions, Preferences,
        //     Devices, UserData/watch-history, AncestorIds, MediaStreamInfos,
        //     …), silently gutting user data. `defer_foreign_keys` only defers
        //     the integrity CHECK, NOT the cascade ACTION — it does not help.
        //     `foreign_keys` cannot be changed inside a transaction, so it must
        //     be set OFF on this connection BEFORE `MIGRATOR.run` opens its
        //     per-migration transactions (SQLite's own recommended table-
        //     rebuild procedure). A `foreign_key_check` afterwards surfaces any
        //     integrity violation the rebuild introduced — see
        //     [`foreign_key_check`] for why it runs on EVERY boot.
        if let Some(path) = &file_path {
            use sqlx::ConnectOptions;
            let mut conn = options.clone().foreign_keys(false).connect().await?;
            crate::normalized_usernames::preflight(&mut conn).await?;
            adopt_jellyfin_database(&mut conn, path).await?;
            let snapshot = backup_before_migrations(&mut conn, path).await?;
            MIGRATOR.run(&mut conn).await?;
            // Every boot, and never fatal (a failure warns and the next boot
            // tries again): see `drop_planner_statistics`.
            match drop_planner_statistics(&mut conn).await {
                Ok(true) => tracing::info!(
                    "dropped the planner statistics (sqlite_stat1, sqlite_stat4) an ANALYZE \
                     left: an earlier version's Optimize Database task, a manual one, or the \
                     Jellyfin this database came from"
                ),
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    error = %error,
                    "could not drop the planner statistics; queries may not follow their \
                     pinned plans until a later boot drops them"
                ),
            }
            log_dangling_row_cleanup(&mut conn).await?;
            crate::normalized_usernames::repair(&mut conn).await?;
            foreign_key_check(&mut conn).await?;
            sqlx::Connection::close(conn).await?;
            if let Some(snapshot) = snapshot {
                discard_snapshot(&snapshot);
            }
        }
        Self::connect_with(options, pool_size, file_path).await
    }

    /// Connects to the PostgreSQL database `settings` name, once it is checked
    /// that Ferrofin can run on it ([`PostgresPools::connect`]). `pool_size` and
    /// `statement_cache` are as in [`Database::connect_tuned`]. Call
    /// [`Database::run_migrations`] afterwards to apply the schema.
    ///
    /// # Errors
    /// Returns [`DbError::Postgres`], naming the setting to change, when the
    /// database cannot be used.
    pub async fn connect_postgres(
        settings: &PostgresSettings,
        pool_size: Option<u32>,
        statement_cache: Option<u32>,
    ) -> Result<Self> {
        let pools = PostgresPools::connect(
            settings,
            pool_size.unwrap_or_else(default_pool_size),
            statement_cache_capacity(statement_cache),
        )
        .await?;
        Ok(Self::on_postgres(pools))
    }

    /// The handle over PostgreSQL's pools.
    pub(crate) fn on_postgres(pools: PostgresPools) -> Self {
        Self {
            pool: Pool::Postgres(pools.read),
            writer: Pool::PostgresWriter(pools.write),
            config: Pool::Postgres(pools.config),
            coord: Pool::Postgres(pools.coord),
            backend: BackendParts::Postgres,
            maintenance: Arc::default(),
            rows: Arc::new(crate::row_cache::RowCache::new()),
            invalidation: Arc::default(),
        }
    }

    /// Opens a pool against a fresh, isolated in-memory SQLite database, kept
    /// alive for the handle's lifetime. Intended for tests.
    ///
    /// The database is a uniquely-named shared-cache in-memory database, which
    /// exists only while a connection to it is open. One connection is held
    /// open for the handle's lifetime (the keeper), so the schema survives when
    /// a pooled connection is closed and replaced: the replacement would
    /// otherwise open a fresh, empty database.
    ///
    /// One connection serves as reader and writer, so an open transaction makes
    /// every other statement wait for it.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if a connection or the
    /// pool cannot be opened.
    pub async fn connect_in_memory() -> Result<Self> {
        use sqlx::ConnectOptions;
        // Same process-wide setup as the file-backed path: without it a
        // connection would have no `ferrofin_random()` and every random-ordered
        // query would fail with "no such function".
        init_sqlite();
        // An explicit, uniquely-named shared-cache URI (rather than
        // `sqlite::memory:`, whose name sqlx randomises per parsed options) so
        // the same name can be re-parsed for each connection instead of holding
        // one shared options, or the keeper connection, across the pool's
        // `connect_with` await. That keeps this future about as small as it was
        // before the keeper existed — otherwise `clippy::large_futures` fires in
        // callers that `.await` it.
        let id = IN_MEMORY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let uri = format!("file:ferrofin-mem-{id}?mode=memory&cache=shared");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            // As on the reader and writer pools, no ping before an acquire: a caller
            // dropped during it closes the connection. Unlike theirs, no idle or age
            // limit closes it either.
            .test_before_acquire(false)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(
                SqliteConnectOptions::from_str(&uri)?
                    .foreign_keys(true)
                    .statement_cache_capacity(DEFAULT_STATEMENT_CACHE_CAPACITY),
            )
            .await?;
        // The keeper is never queried; opened last, it only holds the
        // shared-cache database open so a replacement pool connection still
        // finds the schema.
        let keeper = SqliteConnectOptions::from_str(&uri)?
            .foreign_keys(true)
            .statement_cache_capacity(DEFAULT_STATEMENT_CACHE_CAPACITY)
            .connect()
            .await?;
        // Reader and writer are the SAME 1-connection pool; the shared cache
        // keeps the keeper and any replacement connection on one database.
        // An in-memory database has no WAL, so nothing checkpoints on it.
        Ok(Self {
            pool: Pool::Sqlite(pool.clone()),
            writer: Pool::Sqlite(pool.clone()),
            config: Pool::Sqlite(pool.clone()),
            coord: Pool::Sqlite(pool.clone()),
            backend: BackendParts::Sqlite(SqliteParts {
                snapshotter: pool.clone(),
                checkpointer: pool,
                checkpoints: Arc::default(),
                file_path: None,
                _mem_keeper: Some(Arc::new(tokio::sync::Mutex::new(keeper))),
            }),
            maintenance: Arc::default(),
            rows: Arc::new(crate::row_cache::RowCache::new()),
            invalidation: Arc::default(),
        })
    }

    /// Builds the reader, writer, snapshot and checkpoint pools from
    /// fully-formed connect options, and spawns the checkpoint task
    /// ([`crate::wal_checkpoints::run`]) the writer's commits hand their
    /// checkpoints to.
    ///
    /// `pool_size` `None` selects [`default_pool_size`] for the reader pool;
    /// the writer pool is always exactly one connection (SQLite allows one
    /// writer at a time regardless). Each sqlx SQLite connection is backed by
    /// its own dedicated OS thread (libsqlite3 is synchronous C), so the
    /// reader pool size is the concurrent-read thread count.
    async fn connect_with(
        options: SqliteConnectOptions,
        pool_size: Option<u32>,
        file_path: Option<std::path::PathBuf>,
    ) -> Result<Self> {
        let max_connections = pool_size.unwrap_or_else(default_pool_size);
        let snapshotter = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(options.clone());
        let checkpointer = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(options.clone());
        let checkpoints = Arc::new(crate::wal_checkpoints::WalCheckpoints::default());
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            // No ping before each acquire: an idle SQLite connection is a
            // handle and a thread of this process, with no peer to lose, so the
            // ping only costs every statement a round trip to that thread. The
            // pool still pings a connection when it comes back.
            .test_before_acquire(false)
            .connect_with(options.clone())
            .await?;
        let writer_holds = Arc::new(crate::writer_holds::WriterHolds::default());
        let writer = writer_pool_options(&checkpoints, &writer_holds)
            .connect_with(options)
            .await?;
        tokio::spawn(tracing::Instrument::instrument(
            crate::wal_checkpoints::run(
                checkpointer.clone(),
                writer.clone(),
                Arc::clone(&checkpoints),
            ),
            tracing::info_span!(parent: None, "wal_checkpoints"),
        ));
        // Warns once the writer stays out longer than a write waits for it.
        tokio::spawn(tracing::Instrument::instrument(
            crate::writer_holds::watch(
                writer.clone(),
                Arc::clone(&writer_holds),
                writer.options().get_acquire_timeout(),
            ),
            tracing::info_span!(parent: None, "writer_holds"),
        ));
        // One-time at startup: the reader pool size is the concurrent-read thread
        // count (each sqlx SQLite connection owns a dedicated OS thread), the
        // single operational knob behind read throughput.
        tracing::info!(
            reader_connections = max_connections,
            writer_connections = 1,
            "database pools opened"
        );
        Ok(Self {
            pool: Pool::Sqlite(pool),
            config: Pool::Sqlite(writer.clone()),
            coord: Pool::Sqlite(writer.clone()),
            writer: Pool::Sqlite(writer),
            backend: BackendParts::Sqlite(SqliteParts {
                snapshotter,
                checkpointer,
                checkpoints,
                file_path,
                _mem_keeper: None,
            }),
            maintenance: Arc::default(),
            rows: Arc::new(crate::row_cache::RowCache::new()),
            invalidation: Arc::default(),
        })
    }

    /// Applies all pending migrations (currently `0001_initial`) to the
    /// database, bringing it to the head schema. Idempotent — already-applied
    /// migrations are skipped.
    ///
    /// # Errors
    /// Returns [`DbError::Migrate`](crate::DbError::Migrate) if a migration
    /// fails to apply, and on PostgreSQL what
    /// [`migrate`](crate::postgres::schema::migrate) does.
    pub async fn run_migrations(&self) -> Result<()> {
        match &self.writer {
            Pool::Sqlite(_) => {}
            Pool::Postgres(writer) | Pool::PostgresWriter(writer) => {
                return crate::postgres::schema::migrate(writer).await;
            }
        }
        // File-backed databases were already migrated on a dedicated
        // connection inside `connect_sized` (see the staleness note there);
        // this pass is then a no-op. It remains the real migration path for
        // the in-memory test database, whose single shared connection cannot
        // go stale.
        // No foreign-key check here before the snapshot is deleted: a
        // file-backed database reaches this point already migrated and checked,
        // so it has nothing pending and gets no snapshot.
        let writer = self.sqlite_writer()?;
        let snapshot = match &self.backend.sqlite()?.file_path {
            Some(path) => {
                let mut conn = writer.acquire().await?;
                backup_before_migrations(&mut conn, path).await?
            }
            None => None,
        };
        // One-time on the fresh/upgrade path: which schema head we brought the DB
        // to. `MIGRATOR.run` is idempotent, so this logs the target head, not
        // necessarily a newly-applied set.
        let head = MIGRATOR.iter().last().map(|m| m.version);
        {
            let mut conn = writer.acquire().await?;
            crate::normalized_usernames::preflight(&mut conn).await?;
            // Same rule as the file path above: a table rebuild (`0007`,
            // `0032`) must not cascade-delete child rows, so foreign keys go
            // OFF for the run — outside any transaction — and back ON after.
            // The in-memory test database is the one that actually migrates
            // here, and a test seeding rows between two chain heads would
            // otherwise lose them exactly as a real upgrade would with FKs on.
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *conn)
                .await?;
            let run = MIGRATOR.run(&mut *conn).await;
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *conn)
                .await?;
            run?;
            crate::normalized_usernames::repair(&mut conn).await?;
        }
        if let Some(snapshot) = snapshot {
            discard_snapshot(&snapshot);
        }
        tracing::info!(
            migrations = MIGRATOR.iter().count(),
            head,
            "database migrations applied"
        );
        // The by-name half of migration 0028's backfill. It cannot live in the
        // chain because a by-name row's key is `{Type}-{Name.RemoveDiacritics()}`
        // and SQLite has no `RemoveDiacritics`; see
        // `presentation_key::backfill_by_name_presentation_keys` for why a
        // keyless by-name row is an item-loss bug and not a cosmetic one. The
        // pass is indexed on `Type` and idempotent, so a repaired database pays
        // one index range scan per boot.
        crate::presentation_key::backfill_by_name_presentation_keys(&self.writer).await?;
        Ok(())
    }

    /// Which database is open.
    #[must_use]
    pub fn backend(&self) -> sql::Backend {
        match self.backend {
            BackendParts::Sqlite(_) => sql::Backend::Sqlite,
            BackendParts::Postgres => sql::Backend::Postgres,
        }
    }

    /// The **reader** pool, for `SELECT`-shaped queries (`fetch_*`).
    ///
    /// Writes routed here still work (WAL + busy timeout), but belong on
    /// [`Database::writer`] so they queue on the dedicated writer connection
    /// instead of occupying a reader slot.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The reader pool as sqlx's own, for what only SQLite has: a `PRAGMA`,
    /// `sqlite_master`, `EXPLAIN QUERY PLAN`, a trigger. Everything else runs a
    /// [`crate::sql`] statement on [`Database::pool`]
    /// (`tests/sql_boundary.rs` lists the files outside this crate that may
    /// call it).
    ///
    /// # Errors
    /// Returns [`DbError::SqliteOnly`] when the open database is not SQLite.
    pub fn sqlite_pool(&self) -> Result<&SqlitePool> {
        match &self.pool {
            Pool::Sqlite(pool) => Ok(pool),
            Pool::Postgres(_) | Pool::PostgresWriter(_) => Err(DbError::SqliteOnly),
        }
    }

    /// [`Database::sqlite_pool`] for the writer pool.
    ///
    /// # Errors
    /// Returns [`DbError::SqliteOnly`] when the open database is not SQLite.
    pub fn sqlite_writer(&self) -> Result<&SqlitePool> {
        match &self.writer {
            Pool::Sqlite(pool) => Ok(pool),
            Pool::Postgres(_) | Pool::PostgresWriter(_) => Err(DbError::SqliteOnly),
        }
    }

    /// Turns on this handle's cross-request row caches ([`crate::row_cache`]), for every clone,
    /// with entries kept for `ttl` ([`crate::row_cache::ROW_CACHE_TTL`] by default). The
    /// composition root does, once; until then every read goes to the database.
    pub fn enable_row_cache(&self, ttl: std::time::Duration) {
        self.rows.enable(ttl);
    }

    /// Whether [`Database::enable_row_cache`] has run. Test-only: the server's
    /// integration tests check with it that the composition root turned the caches on.
    #[must_use]
    pub fn row_cache_enabled(&self) -> bool {
        self.rows.enabled()
    }

    /// Announces this handle's committed invalidations to `sink`, for every clone: the
    /// composition root installs one that publishes them on the cross-pod bus
    /// ([`crate::invalidation`]). Without one, an invalidation clears only this process.
    pub fn set_invalidation_sink(&self, sink: Arc<dyn crate::invalidation::InvalidationSink>) {
        *self
            .invalidation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    /// Stops announcing invalidations (shutdown, or a single-process test).
    pub fn clear_invalidation_sink(&self) {
        *self
            .invalidation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Hands one invalidation to the sink, if one is installed. Called after the local
    /// cache was already cleared, never instead of it.
    fn announce_invalidation(&self, cache: &str, key: &str) {
        let sink = self
            .invalidation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(sink) = sink {
            sink.invalidated(crate::invalidation::Invalidation { cache, key });
        }
    }

    /// A user's `Permissions` and `Preferences` rows, from the cross-request cache or, on a miss,
    /// the database ([`crate::row_cache`]).
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if a read fails.
    pub async fn user_policy(
        &self,
        user_id: &str,
    ) -> Result<Arc<crate::row_cache::UserPolicyRows>> {
        if let Some(hit) = self.rows.policy(user_id) {
            return Ok(hit);
        }
        let generation = self.rows.policy_generation();
        let permissions =
            sql::query_as(r#"SELECT "Kind", "Value" FROM "Permissions" WHERE "UserId" = ?"#)
                .bind(user_id)
                .fetch_all(&self.pool)
                .await?;
        let preferences =
            sql::query_as(r#"SELECT "Kind", "Value" FROM "Preferences" WHERE "UserId" = ?"#)
                .bind(user_id)
                .fetch_all(&self.pool)
                .await?;
        let rows = crate::row_cache::UserPolicyRows {
            permissions,
            preferences,
        };
        Ok(self.rows.put_policy(generation, user_id, rows))
    }

    /// Drops `user_id`'s cached policy rows. Called after a committed write to that user's
    /// `Permissions`, `Preferences` or `Users` row.
    pub fn invalidate_user_policy(&self, user_id: &str) {
        self.rows.invalidate_policy(Some(user_id));
        self.announce_invalidation("rows", &format!("user:{user_id}"));
    }

    /// Drops every user's cached policy rows, after a write that touched several users.
    pub fn invalidate_all_user_policies(&self) {
        self.rows.invalidate_policy(None);
        self.announce_invalidation("rows", "all");
    }

    /// The cached library set, when one is live ([`crate::row_cache`]).
    #[must_use]
    pub fn cached_libraries(&self) -> Option<Arc<crate::row_cache::LibrarySet>> {
        self.rows.libraries()
    }

    /// Starts reading the library set: take it before reading the rows and options, and
    /// [`store`](crate::row_cache::LibraryLoad::store) what was read. While it is held, any item
    /// write keeps what it read out of the cache.
    pub fn begin_library_load(&self) -> crate::row_cache::LibraryLoad<'_> {
        self.rows.begin_library_load()
    }

    /// Drops the cached library set. Called after a committed write that adds, removes, renames
    /// or edits a library, its row or its options, or a view's or the playlists folder's row.
    pub fn invalidate_libraries(&self) {
        self.rows.invalidate_libraries();
        self.announce_invalidation("rows", "libraries");
    }

    /// Called after a committed write to the `BaseItems` rows `ids` (stored GUID form): drops the
    /// cached library set if one of them is in it (a library, a row above one, a view or the
    /// playlists folder).
    pub fn note_items_written<'a>(&self, ids: impl IntoIterator<Item = &'a str>) {
        self.rows.note_items_written(ids);
    }

    /// Counts library items grouped by their stored (C#) `Type` name.
    ///
    /// Feeds the `ferrofin_library_items{type=…}` metric gauge. Runs on the read
    /// pool over the `IX_BaseItems_Type_CleanName` index; the placeholder seed
    /// row (`Type = 'PLACEHOLDER'`) is included as-is (the metric wiring maps the
    /// stored name to its last `.`-segment, so callers filter as they see fit).
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the query fails.
    pub async fn item_counts_by_type(&self) -> Result<Vec<(String, i64)>> {
        let rows: Vec<(String, i64)> =
            sql::query_as(r#"SELECT "Type", COUNT(*) FROM "BaseItems" GROUP BY "Type""#)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows)
    }

    /// How many Live TV tuner hosts are configured, read from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn live_tv_tuner_count(&self) -> Result<i64> {
        let count: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "FerrofinLiveTvTunerHosts""#)
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// Whether any Live TV tuner host is configured, from the cross-request cache or, on a miss,
    /// [`Database::live_tv_tuner_count`] ([`crate::row_cache`]).
    ///
    /// The Live TV availability gate reads this — C# `LiveTvManager.IsLiveTvEnabled` tests
    /// `TunerHosts.Length > 0` on the `LiveTvOptions` it holds in memory, and with no tuner
    /// Jellyfin leaves the Live TV view out of `GetUserViews` entirely.
    ///
    /// # Errors
    ///
    /// Returns an error if the read fails.
    pub async fn live_tv_tuner_hosts_exist(&self) -> Result<bool> {
        if let Some(hit) = self.rows.tuner_hosts_exist() {
            return Ok(hit);
        }
        let generation = self.rows.tuner_generation();
        let exist = self.live_tv_tuner_count().await? > 0;
        Ok(self.rows.put_tuner_hosts_exist(generation, exist))
    }

    /// Drops the cached answer of [`Database::live_tv_tuner_hosts_exist`]. Called after a
    /// committed write to `FerrofinLiveTvTunerHosts`.
    pub fn invalidate_live_tv_tuner_hosts(&self) {
        self.rows.invalidate_tuner_hosts();
        self.announce_invalidation("rows", "tuners");
    }

    /// Writes a `FerrofinMeta` value, replacing any existing one.
    ///
    /// The table is Ferrofin's own bookkeeping — one-shot import and repair
    /// markers — never anything Jellyfin reads.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    pub async fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        sql::query(
            r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, ?2)
               ON CONFLICT("Key") DO UPDATE SET "Value" = excluded."Value""#,
        )
        .bind(key)
        .bind(value)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    /// A display-preferences row's `HomeSection` children, ordered by `Order`,
    /// then `Id`.
    ///
    /// Stands in for EF's `.Include(e => e.HomeSections)` eager-load, which the
    /// flat `sqlx` seam has no equivalent for. A Jellyfin database holds several
    /// rows per `Order` (upstream's save never deletes the old ones), loaded in
    /// `Id` order, so the newest comes last and wins where a caller keys them by
    /// `Order`, as upstream's `GET /DisplayPreferences` does.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn home_sections(
        &self,
        display_preferences_id: i64,
    ) -> Result<Vec<HomeSectionEntity>> {
        let rows = sql::query_as::<HomeSectionEntity>(
            r#"SELECT "Id", "DisplayPreferencesId", "Order", "Type"
               FROM "HomeSection"
               WHERE "DisplayPreferencesId" = ?1
               ORDER BY "Order", "Id""#,
        )
        .bind(display_preferences_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Replaces a display-preferences row's `HomeSection` children with
    /// `sections`, each `(order, type discriminant)`.
    ///
    /// A wholesale replace, mirroring the C# controller's
    /// `HomeSections.Clear()` + re-add that `UpdateDisplayPreferences` flushes.
    /// One transaction, so a concurrent read never sees the empty window
    /// between the delete and the inserts.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    pub async fn replace_home_sections(
        &self,
        display_preferences_id: i64,
        sections: &[(i32, i32)],
    ) -> Result<()> {
        let mut tx = self.writer.begin_write().await?;
        sql::query(r#"DELETE FROM "HomeSection" WHERE "DisplayPreferencesId" = ?1"#)
            .bind(display_preferences_id)
            .execute(&mut *tx)
            .await?;
        for (order, type_) in sections {
            sql::query(
                r#"INSERT INTO "HomeSection" ("DisplayPreferencesId", "Order", "Type")
                   VALUES (?1, ?2, ?3)"#,
            )
            .bind(display_preferences_id)
            .bind(*order)
            .bind(*type_)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Writes a Live TV listing provider, replacing any row with the same id.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    pub async fn upsert_live_tv_listing_provider(
        &self,
        id: &str,
        kind: &str,
        path: &str,
        data: &str,
    ) -> Result<()> {
        sql::query(
            r#"INSERT INTO "FerrofinLiveTvListingProviders" ("Id","Type","Path","Data") VALUES (?1,?2,?3,?4)
               ON CONFLICT("Id") DO UPDATE SET "Type"=excluded."Type","Path"=excluded."Path","Data"=excluded."Data""#,
        )
        .bind(id)
        .bind(kind)
        .bind(path)
        .bind(data)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    /// Every Live TV tuner host as `(id, url, type, data)`, id-ordered.
    ///
    /// Test-only, but not `#[cfg(test)]`: its callers are tests in this crate's
    /// `tests/` and in `ferrofin-core`. The server reads these rows through `ferrofin-livetv`.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn live_tv_tuner_hosts(&self) -> Result<Vec<(String, String, String, String)>> {
        let rows = sql::query_as(
            r#"SELECT "Id", "Url", "Type", "Data" FROM "FerrofinLiveTvTunerHosts" ORDER BY "Id""#,
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Every Live TV listing provider as `(id, type, path)`, id-ordered.
    ///
    /// Test-only, but not `#[cfg(test)]`: its callers are tests in this crate's
    /// `tests/` and in `ferrofin-core`. The server reads these rows through `ferrofin-livetv`.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn live_tv_listing_providers(&self) -> Result<Vec<(String, String, String)>> {
        let rows = sql::query_as(
            r#"SELECT "Id", "Type", "Path" FROM "FerrofinLiveTvListingProviders" ORDER BY "Id""#,
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Removes every Live TV tuner host.
    ///
    /// Deliberately unconditional rather than `#[cfg(test)]`: its caller is a
    /// test in ANOTHER crate, and `cfg(test)` only applies while this one is
    /// being tested. Drops the cached answer of [`Database::live_tv_tuner_hosts_exist`].
    ///
    /// # Errors
    ///
    /// Returns an error if the delete fails.
    pub async fn delete_all_live_tv_tuner_hosts(&self) -> Result<()> {
        sql::query(r#"DELETE FROM "FerrofinLiveTvTunerHosts""#)
            .execute(&self.writer)
            .await?;
        self.invalidate_live_tv_tuner_hosts();
        Ok(())
    }

    /// Writes a Live TV tuner host, replacing any row with the same id, then drops the cached
    /// answer of [`Database::live_tv_tuner_hosts_exist`].
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    pub async fn upsert_live_tv_tuner_host(
        &self,
        id: &str,
        url: &str,
        kind: &str,
        data: &str,
    ) -> Result<()> {
        sql::query(
            r#"INSERT INTO "FerrofinLiveTvTunerHosts" ("Id","Url","Type","Data") VALUES (?1,?2,?3,?4)
               ON CONFLICT("Id") DO UPDATE SET "Url"=excluded."Url","Type"=excluded."Type","Data"=excluded."Data""#,
        )
        .bind(id)
        .bind(url)
        .bind(kind)
        .bind(data)
        .execute(&self.writer)
        .await?;
        self.invalidate_live_tv_tuner_hosts();
        Ok(())
    }

    /// Every `(item id, provider key, provider value)` recorded for `ids`, with
    /// each id in its stored (uppercase, hyphenated) GUID form.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn provider_ids_for_items(
        &self,
        ids: &[String],
    ) -> Result<Vec<(String, String, String)>> {
        let mut out = Vec::new();
        for chunk in crate::padded_in_chunks(ids, self.backend().list_max()) {
            let placeholders = crate::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT "ItemId", "ProviderId", "ProviderValue" FROM "BaseItemProviders"
                   WHERE "ItemId" IN ({placeholders})"#,
            );
            let mut query = sql::query_as::<(String, String, String)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            out.extend(query.fetch_all(self.pool()).await?);
        }
        Ok(out)
    }

    /// The `Data` blob of each of `ids` that has one, keyed by the id in its
    /// stored (uppercase, hyphenated) GUID form.
    ///
    /// A season's or episode's TMDB link depends on its SERIES' `DisplayOrder`,
    /// which lives in that blob rather than a column, so a page of episodes
    /// reads the owning series' blobs in one query.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn item_data_blobs(&self, ids: &[String]) -> Result<Vec<(String, String)>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in crate::padded_in_chunks(ids, self.backend().list_max()) {
            let placeholders = crate::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT "Id", "Data" FROM "BaseItems"
                   WHERE "Id" IN ({placeholders}) AND "Data" IS NOT NULL"#,
            );
            let mut query = sql::query_as::<(String, String)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            out.extend(query.fetch_all(self.pool()).await?);
        }
        Ok(out)
    }

    /// The `Studios` column of the rows among `ids` that have one, keyed by the
    /// id in its stored (uppercase, hyphenated) GUID form.
    ///
    /// One query for a page of episodes/seasons, whose `SeriesStudio` is
    /// `series.Studios.FirstOrDefault()` (v10.11.8
    /// Emby.Server.Implementations/Dto/DtoService.cs:1228-1234 and :1256-1262)
    /// — a value that lives on the SERIES row, not on the item being projected.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn item_studios(&self, ids: &[String]) -> Result<Vec<(String, String)>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in crate::padded_in_chunks(ids, self.backend().list_max()) {
            let placeholders = crate::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT "Id", "Studios" FROM "BaseItems"
                   WHERE "Id" IN ({placeholders}) AND "Studios" IS NOT NULL AND "Studios" <> ''"#,
            );
            let mut query = sql::query_as::<(String, String)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            out.extend(query.fetch_all(self.pool()).await?);
        }
        Ok(out)
    }

    /// The `OriginalLanguage` of each of `ids` that has one, as `(Id,
    /// OriginalLanguage)` pairs in the stored GUID form.
    ///
    /// One query for a page of episodes, whose default audio stream follows
    /// `GetInheritedOriginalLanguage()` — the SERIES' original language when
    /// the episode has none of its own (v12.2
    /// MediaBrowser.Controller/Entities/TV/Episode.cs:157-160).
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn item_original_languages(&self, ids: &[String]) -> Result<Vec<(String, String)>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in crate::padded_in_chunks(ids, self.backend().list_max()) {
            let placeholders = crate::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT "Id", "OriginalLanguage" FROM "BaseItems"
                   WHERE "Id" IN ({placeholders}) AND "OriginalLanguage" IS NOT NULL"#,
            );
            let mut query = sql::query_as::<(String, String)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            out.extend(query.fetch_all(self.pool()).await?);
        }
        Ok(out)
    }

    /// How many alternate-version rows point at each of `primary_ids` through
    /// `PrimaryVersionId`, keyed by the primary's id in its stored (uppercase,
    /// hyphenated) GUID form. Primaries with no alternate are absent.
    ///
    /// The number behind a list page's `MediaSourceCount` (`linked + local +
    /// 1`, `Video.GetMediaSourceCount`) when the page did not ask for the
    /// sources themselves — a count over the partial `PrimaryVersionId` index
    /// instead of the full rows the `MediaSources` field needs.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn alternate_version_counts(
        &self,
        primary_ids: &[String],
    ) -> Result<Vec<(String, i64)>> {
        let mut out = Vec::new();
        for chunk in crate::padded_in_chunks(primary_ids, self.backend().list_max()) {
            let placeholders = crate::numbered_placeholders(1..=chunk.len());
            // The seeded placeholder row is excluded exactly as the full-row
            // read (`get_items_by_primary_version_batch`) excludes it.
            let sql = format!(
                r#"SELECT "PrimaryVersionId", COUNT(*) FROM "BaseItems"
                   WHERE "PrimaryVersionId" IN ({placeholders}) AND "Id" <> ?{}
                   GROUP BY "PrimaryVersionId""#,
                chunk.len() + 1
            );
            let mut query = sql::query_as::<(String, i64)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            query = query.bind(crate::PLACEHOLDER_ITEM_ID);
            out.extend(query.fetch_all(self.pool()).await?);
        }
        Ok(out)
    }

    /// The [`ImageParentRow`] projection of each of `ids` that exists, keyed
    /// by the id in its stored (uppercase, hyphenated) GUID form.
    ///
    /// One batched read per hop of the DTO service's inherited-images walk
    /// (`DtoService.AddInheritedImages`), instead of a full 72-column row per
    /// parent per item.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn image_parent_rows(&self, ids: &[String]) -> Result<Vec<ImageParentRow>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in crate::padded_in_chunks(ids, self.backend().list_max()) {
            let placeholders = crate::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT "Id", "Type", "ParentId", "OwnerId", "SeriesId", "SeasonId",
                          "AlbumArtists", "Path", "LUFS", "NormalizationGain"
                   FROM "BaseItems" WHERE "Id" IN ({placeholders})"#,
            );
            let mut query = sql::query_as::<ImageParentRow>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            out.extend(query.fetch_all(self.pool()).await?);
        }
        Ok(out)
    }

    /// Every row of the stored `type_name` (a CLR type name such as
    /// `MediaBrowser.Controller.Entities.CollectionFolder`) as
    /// `(Id, Path, Data)` — the candidate set of
    /// `LibraryManager.GetCollectionFolders(item)` (the user root's children,
    /// matched on `Path` or on the `PhysicalLocationsList` inside `Data`,
    /// which the caller parses).
    ///
    /// An equality on `Type` so the `Type`-led indexes serve it: a `LIKE`
    /// suffix match scans the whole table, and this read sits on every list
    /// page whose image walk reaches a library root.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn rows_of_type(
        &self,
        type_name: &str,
    ) -> Result<Vec<(String, Option<String>, Option<String>)>> {
        Ok(
            sql::query_as(r#"SELECT "Id", "Path", "Data" FROM "BaseItems" WHERE "Type" = ?1"#)
                .bind(type_name)
                .fetch_all(self.pool())
                .await?,
        )
    }

    /// Names the `PhotoAlbum` rows among `ids`, keyed by the id in its stored
    /// (uppercase, hyphenated) GUID form.
    ///
    /// A photo's `Album`/`AlbumId` come from its parent album, and a page of
    /// photos resolves them all in one query rather than one per photo. Rows
    /// that are not a `PhotoAlbum` — a loose photo's collection folder, say —
    /// are simply absent from the result.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn photo_album_names(&self, ids: &[String]) -> Result<Vec<(String, String)>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in crate::padded_in_chunks(ids, self.backend().list_max()) {
            let placeholders = crate::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT "Id", "Name" FROM "BaseItems"
                   WHERE "Id" IN ({placeholders})
                     AND "Type" LIKE '%.PhotoAlbum' AND "Name" IS NOT NULL"#,
            );
            let mut query = sql::query_as::<(String, String)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            out.extend(query.fetch_all(self.pool()).await?);
        }
        Ok(out)
    }

    /// `Playlist.OwnerUserId` of each of the playlists among `ids` (stored
    /// GUID form) that has an owner: `(PlaylistId, OwnerUserId)` from
    /// `FerrofinPlaylists`. A playlist with no owner (an older build's
    /// user-less API-key create, or a `Data` naming none) and an id that is
    /// no playlist are absent.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn playlist_owners(&self, ids: &[String]) -> Result<Vec<(String, String)>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in crate::padded_in_chunks(ids, self.backend().list_max()) {
            let placeholders = crate::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT "PlaylistId", "OwnerUserId" FROM "FerrofinPlaylists"
                   WHERE "PlaylistId" IN ({placeholders}) AND "OwnerUserId" IS NOT NULL"#,
            );
            let mut query = sql::query_as::<(String, String)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            out.extend(query.fetch_all(self.pool()).await?);
        }
        Ok(out)
    }

    /// Records that a start of `build` (the server's version) got through its
    /// start-time conversions and imports on this database, under
    /// [`STARTED_KEY`], which the export requires of the build exporting it.
    /// Only for a start where every one succeeded: a start where one failed
    /// (it warned, and runs again at the next start) calls
    /// [`Database::clear_started`] instead (gl-1952).
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the write fails.
    pub async fn record_started(&self, build: &str) -> Result<()> {
        self.meta_set(STARTED_KEY, build).await
    }

    /// Removes the record [`Database::record_started`] left, for a start
    /// where a start-time conversion failed, so the export refuses the
    /// database until a start gets through them all (gl-1952).
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the write fails.
    pub async fn clear_started(&self) -> Result<()> {
        sql::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" = ?1"#)
            .bind(STARTED_KEY)
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    /// Reads a `FerrofinMeta` value (Ferrofin's own key/value table), or [`None`]
    /// when the key is unset.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the query fails.
    pub async fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let value =
            sql::query_scalar(r#"SELECT "Value" FROM "FerrofinMeta" WHERE "Key" = ?1 LIMIT 1"#)
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        Ok(value)
    }

    /// The adoption record, if this database was adopted from a Jellyfin
    /// generation by a Ferrofin that wrote one (see [`AdoptionState`]). `None` on
    /// PostgreSQL, where nothing is adopted.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the query fails.
    pub async fn adoption_state(&self) -> Result<Option<AdoptionState>> {
        let Pool::Sqlite(pool) = &self.pool else {
            return Ok(None);
        };
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'FerrofinAdoption'",
        )
        .fetch_optional(pool)
        .await?;
        if exists.is_none() {
            return Ok(None);
        }
        let row: Option<(String, i64)> = sqlx::query_as(
            r#"SELECT "Generation", "MembershipImportDone" FROM "FerrofinAdoption" LIMIT 1"#,
        )
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(generation, done)| AdoptionState {
            generation,
            membership_import_done: done != 0,
        }))
    }

    /// Whether Jellyfin's `__EFMigrationsHistory` records `migration_id`, i.e.
    /// Jellyfin already ran that routine here before Ferrofin adopted the
    /// database. Always `false` on a Ferrofin-native database, which has no
    /// such table (adoption keeps it untouched), and on PostgreSQL.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the query fails.
    pub async fn jellyfin_migration_applied(&self, migration_id: &str) -> Result<bool> {
        let Pool::Sqlite(pool) = &self.pool else {
            return Ok(false);
        };
        jellyfin_migration_applied(&mut *pool.acquire().await?, migration_id).await
    }

    /// Plants an adoption record as the gate would — for tests of the boot
    /// repairs that key on it (an in-memory database never goes through the
    /// gate). Test-only, but not `#[cfg(test)]`: its callers are
    /// `ferrofin-core`'s unit tests, which `#[cfg(test)]` here would not reach.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the write fails.
    #[doc(hidden)]
    pub async fn record_adoption(&self, generation: &str) -> Result<()> {
        let writer = self.sqlite_writer()?;
        sqlx::query(ADOPTION_TABLE_DDL).execute(writer).await?;
        sqlx::query(
            r#"INSERT INTO "FerrofinAdoption" ("Generation", "AdoptedAt", "MembershipImportDone")
               VALUES (?1, CURRENT_TIMESTAMP, 0)"#,
        )
        .bind(generation)
        .execute(writer)
        .await?;
        Ok(())
    }

    /// The single-connection **writer** pool, for `INSERT`/`UPDATE`/`DELETE`
    /// (`.execute(...)`) and write transactions ([`Pool::begin_write`]).
    ///
    /// One connection means concurrent writes queue asynchronously in-process
    /// rather than colliding inside SQLite and burning the busy timeout. For
    /// the in-memory test database this is the same pool as
    /// [`Database::pool`].
    ///
    /// Every write transaction begins with [`Pool::begin_write`], never
    /// [`Pool::begin`]. Another process (the previous version during a rolling
    /// update) still writes the same file, and SQLite waits out the busy
    /// timeout only for a lock taken with no transaction open: a deferred
    /// transaction that has read fails its first write at once, with
    /// `SQLITE_BUSY` while the other holds the lock, or `SQLITE_BUSY_SNAPSHOT`
    /// when it committed after the read.
    #[must_use]
    pub fn writer(&self) -> &Pool {
        &self.writer
    }

    /// Begins the per-key configuration write transaction: a `READ COMMITTED`
    /// transaction on the dedicated configuration pool (the writer pool on
    /// SQLite), serialised by the `FerrofinConfigVersions` row lock instead of
    /// the database-wide writer lock. Holding one key's lock does not occupy the
    /// single writer connection or block another key on this pod.
    ///
    /// For `ferrofin-cluster`'s `KeyWrite` only: the returned
    /// [`KeyWriteTransaction`](crate::cluster::KeyWriteTransaction) can only
    /// touch the configuration version row and the bus. Other writes take
    /// [`Database::writer`] and its write lock.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`] when no connection can be had or the
    /// transaction cannot begin.
    pub async fn begin_key_write(&self) -> Result<crate::cluster::KeyWriteTransaction> {
        Ok(crate::cluster::KeyWriteTransaction::new(
            self.config.begin_row_locked().await?,
        ))
    }

    /// Begins a `READ COMMITTED` write transaction serialised by the row locks
    /// its statements take, instead of the database-wide writer lock.
    ///
    /// For the HA session writes (`FerrofinSessions`,
    /// `FerrofinLiveStreamSessions`): the per-user admission lock and the
    /// optimistic `RowVersion` updates are the concurrency control, so two pods
    /// can write different sessions at once. On SQLite it is [`Pool::begin_write`],
    /// since the single writer connection already serialises every write.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`] when no connection can be had or the
    /// transaction cannot begin.
    pub async fn begin_row_write(&self) -> Result<sql::Tx<'static>> {
        Ok(self.writer().begin_row_locked().await?)
    }

    /// Begins a `READ COMMITTED` write transaction on the dedicated
    /// coordination pool, serialised by the row locks and fences its statements
    /// take rather than the database-wide writer lock.
    ///
    /// The lease, claim, transcode-ownership and presence hot paths use this so
    /// a long writer transaction (a scan batch, a migration, an admin write)
    /// holding the single writer connection or the database-wide advisory lock
    /// cannot block a heartbeat past its TTL. On SQLite it is
    /// [`Pool::begin_write`], which already serialises every write on the one
    /// writer connection.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`] when no connection can be had or the
    /// transaction cannot begin.
    pub async fn begin_coordination_write(&self) -> Result<sql::Tx<'static>> {
        Ok(self.coord.begin_row_locked().await?)
    }

    /// Begins a read that never sees a number before the rows of the transaction
    /// that took it: for what the database counts itself (`sqlite_sequence`, a
    /// sequence).
    ///
    /// On SQLite any read is one, so this is the reader pool's and waits for no
    /// write. PostgreSQL moves a sequence before the transaction that took the
    /// number commits, so there the read holds the write lock: never begin one
    /// inside a write.
    ///
    /// # Errors
    /// As [`Pool::begin`] on SQLite, as [`Pool::begin_write`] on PostgreSQL.
    pub async fn begin_sequence_read(&self) -> std::result::Result<sql::Tx<'static>, sqlx::Error> {
        match self.pool() {
            Pool::Sqlite(_) => self.pool().begin().await,
            Pool::Postgres(_) | Pool::PostgresWriter(_) => self.writer().begin_write().await,
        }
    }

    /// Checks that a reader connection can be had and answers a query: the
    /// `/health` and `/health/ready` probe (upstream
    /// `DbContextFactoryHealthCheck`, which asks `CanConnectAsync`). It never
    /// touches the writer, so a long write cannot fail it. On SQLite it waits at
    /// most the reader pool's acquire timeout, which is not set here (sqlx's
    /// default, 30 s), and on PostgreSQL at most [`HEALTH_TIMEOUT`].
    ///
    /// # Errors
    ///
    /// Returns the error when no connection can be acquired (the pool is
    /// closed, or saturated past its acquire timeout) or the query fails.
    pub async fn can_connect(&self) -> Result<()> {
        let answer = sql::query("SELECT 1").execute(&self.pool);
        match self.backend {
            BackendParts::Sqlite(_) => answer.await?,
            BackendParts::Postgres => tokio::time::timeout(HEALTH_TIMEOUT, answer)
                .await
                .map_err(|_| crate::DbError::Postgres {
                    reason: format!("it did not answer within {} s", HEALTH_TIMEOUT.as_secs()),
                })??,
        };
        Ok(())
    }

    /// Closes every pool, waiting for checked-out connections to be returned.
    ///
    /// The composition root calls this when a server lifetime ends so that an
    /// in-process restart reopens the file with NO connection from the previous
    /// host still holding it (a lingering connection closing later would
    /// checkpoint its stale WAL over a freshly restored database). It also waits,
    /// however long that takes, for a backup or a vacuum that is running.
    /// Idempotent.
    pub async fn close(&self) {
        self.pool.close().await;
        self.writer.close().await;
        if matches!(&self.backend, BackendParts::Postgres) {
            self.config.close().await;
            self.coord.close().await;
        }
        if let BackendParts::Sqlite(sqlite) = &self.backend {
            sqlite.snapshotter.close().await;
            // After the writer, whose commits start checkpoints. It waits for a
            // running one, and the checkpoint task ends with it.
            sqlite.checkpointer.close().await;
        } else if self.try_maintenance_turn().is_none() {
            // They have a connection of their own there. Minutes for a large library.
            tracing::info!("waiting for the running backup or vacuum of the database to finish");
            drop(self.maintenance.lock().await);
        }
    }

    /// Folds the whole write-ahead log back into the database file and empties
    /// it (`PRAGMA wal_checkpoint(TRUNCATE)`), as the optimization task does
    /// before and after its vacuum.
    ///
    /// It takes its turn with the checkpoint task, so it waits for a
    /// checkpoint the writer's commits started, however long that takes,
    /// instead of answering busy against it: SQLite never waits for another
    /// connection's checkpoint, and the `VACUUM` of a database larger than the
    /// checkpoint threshold starts one. It runs on the writer, so writes queue
    /// behind it in the pool rather than inside SQLite, where a transaction
    /// that read before it writes would fail busy at once. Like any truncating
    /// checkpoint, it waits through the busy timeout for every reader to step
    /// off the log. When they do not in time, SQLite folds back what it can and
    /// leaves the log in place; that is logged, not an error.
    ///
    /// # Errors
    /// Returns the error when the writer cannot be acquired or the checkpoint
    /// fails, and [`DbError::SqliteOnly`] when the database is not SQLite.
    pub async fn truncate_wal(&self) -> Result<()> {
        let sqlite = self.backend.sqlite()?;
        let _turn = sqlite.checkpoints.turn.lock().await;
        // (busy, frames in the log, frames checkpointed)
        let (busy, log, checkpointed): (i64, i64, i64) =
            sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
                .fetch_one(self.sqlite_writer()?)
                .await?;
        if busy != 0 {
            tracing::warn!(
                log_frames = log,
                checkpointed_frames = checkpointed,
                "the write-ahead log was still in use, so it was not emptied"
            );
        }
        Ok(())
    }

    /// Gives the space of deleted and changed rows back, and tells `progress` how
    /// many percent are done. The caller keeps it from running beside a playback or
    /// a scan, and beside a snapshot with [`Database::try_maintenance_turn`].
    ///
    /// On SQLite that is a `VACUUM`, with the write-ahead log emptied before it
    /// (the vacuum writes its copy of the database into it) and after it. There is
    /// no `ANALYZE` there, and no `PRAGMA optimize`: Ferrofin's query plans count on
    /// SQLite having no statistics.
    ///
    /// On PostgreSQL it is a `VACUUM (ANALYZE)` of each table in Ferrofin's schema,
    /// one after the other: the rest of the database is not Ferrofin's. Autovacuum
    /// does the same work as rows change; this is for a server where it is off or
    /// behind. It blocks neither reads nor writes, and has a connection of its own,
    /// because the one writer would keep every write waiting. That connection waits
    /// for a lock as long as the writer does.
    ///
    /// It does nothing there before the library holds an item (folders and the
    /// placeholder do not count), the condition that Jellyfin 12.4's `OptimizeAsync`
    /// has for its `ANALYZE`. PostgreSQL would take every table for empty and keep the
    /// plans it makes for that while the first scan fills them. With autovacuum off a
    /// scan of 50 s then took 97 to 234 s after a `VACUUM`, and 336 s after a
    /// `VACUUM (ANALYZE)`.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) at the first step that fails,
    /// and [`DbError::Postgres`](crate::DbError::Postgres) when the server refuses
    /// the connection.
    pub async fn optimize(&self, progress: impl Fn(f64)) -> Result<()> {
        let options = match &self.writer {
            Pool::Sqlite(writer) => {
                self.truncate_wal().await?;
                sqlx::query("VACUUM").execute(writer).await?;
                progress(75.0);
                // In turn with the background checkpoints: the vacuum's commit has
                // just started one, which the truncation would answer busy against.
                return self.truncate_wal().await;
            }
            Pool::Postgres(writer) | Pool::PostgresWriter(writer) if writer.is_closed() => {
                return Err(sqlx::Error::PoolClosed.into());
            }
            Pool::Postgres(writer) | Pool::PostgresWriter(writer) => writer.connect_options(),
        };
        let mut conn = crate::postgres::open(&options).await?;
        let has_items: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM "BaseItems" WHERE NOT "IsFolder" AND "Type" <> 'PLACEHOLDER')"#,
        )
        .fetch_one(&mut conn)
        .await?;
        if !has_items {
            tracing::info!("the library holds no items yet, so no table is vacuumed");
            sqlx::Connection::close(conn).await?;
            return Ok(());
        }
        let tables = own_tables(&mut conn).await?;
        let total = f64::from(u32::try_from(tables.len()).unwrap_or(u32::MAX));
        for (done, table) in (1_u32..).zip(&tables) {
            sqlx::query(sqlx::AssertSqlSafe(format!("VACUUM (ANALYZE) {table}")))
                .execute(&mut conn)
                .await?;
            progress(100.0 * f64::from(done) / total);
        }
        sqlx::Connection::close(conn).await?;
        Ok(())
    }

    /// Has PostgreSQL gather statistics (`ANALYZE`) on each table in Ferrofin's schema,
    /// the ones [`Database::optimize`] vacuums. While its statistics do not know a
    /// library's items, PostgreSQL expects a handful, and the list of artists tries
    /// every name on every item: it takes seconds. One table without statistics is
    /// enough for a plan that reads all of it for every row. Autovacuum gathers them a
    /// minute or more after the rows came, and leaves a library out that is small
    /// beside the rest of the database.
    ///
    /// It has a connection of its own and takes no lock that a write waits for. A
    /// table that autovacuum or another server is at work on is skipped, and so is one
    /// that Ferrofin's role may not analyze. On SQLite it does nothing: Ferrofin's query
    /// plans count on SQLite having no statistics.
    ///
    /// # Errors
    /// As [`Database::optimize`]. A table that fails leaves out the ones after it.
    pub async fn gather_statistics(&self) -> Result<()> {
        use sqlx::ConnectOptions as _;
        let (Pool::Postgres(writer) | Pool::PostgresWriter(writer)) = &self.writer else {
            return Ok(());
        };
        if writer.is_closed() {
            return Err(sqlx::Error::PoolClosed.into());
        }
        let started = std::time::Instant::now();
        // sqlx warns of any statement slower than a second. On a large library this one
        // is, and nothing is wrong; the info line at the end has its time.
        let options = (*writer.connect_options()).clone();
        let mut conn = crate::postgres::open(&options.disable_statement_logging()).await?;
        let tables = own_tables(&mut conn).await?.join(", ");
        // Without a name it would take every table of the database.
        if !tables.is_empty() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ANALYZE (SKIP_LOCKED) {tables}"
            )))
            .execute(&mut conn)
            .await?;
        }
        sqlx::Connection::close(conn).await?;
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            "ANALYZE of Ferrofin's tables finished"
        );
        Ok(())
    }

    /// Makes the index that a search reads on PostgreSQL, unless it is there. Where
    /// this user may not, the log says what an administrator has to run, and a search
    /// reads every title. On SQLite it does nothing.
    ///
    /// It has a connection of its own, blocks neither reads nor writes, and ends when
    /// [`Database::close`] runs; the next start then makes the index. It can take long,
    /// because it waits for older transactions, so no start waits for it.
    ///
    /// # Errors
    /// As [`Database::optimize`].
    pub async fn build_search_index(&self) -> Result<()> {
        let (Pool::Postgres(pool) | Pool::PostgresWriter(pool)) = &self.pool else {
            return Ok(());
        };
        let options = pool.connect_options();
        let build = crate::postgres::search_index::build(&options);
        // The outer error says that the pool was closed first.
        pool.close_event().do_until(build).await.unwrap_or(Ok(()))
    }

    /// Whether [`Database::close`] has run.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.pool.is_closed()
    }

    /// Writes a consistent snapshot of the database to `dest` (`VACUUM INTO`):
    /// one transaction's view, complete with everything in the WAL, unaffected
    /// by writers that keep going meanwhile — unlike a file copy of a live
    /// WAL-mode database, which a checkpoint can tear mid-read. `dest` must not
    /// exist.
    ///
    /// It runs on the snapshot pool's one connection. `VACUUM INTO` needs only
    /// a read transaction, and holding a writer or reader connection for the
    /// whole copy would queue every write behind it (the writer pool has one
    /// connection) or, on a one-connection reader pool, every read. The cost
    /// is a WAL that cannot be checkpointed back to empty until the snapshot's
    /// read transaction ends, so the copy waits for, and then holds, the
    /// maintenance turn ([`Database::try_maintenance_turn`]).
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the statement fails
    /// (including when `dest` already exists), and [`DbError::SqliteOnly`] when
    /// the database is not SQLite.
    pub async fn snapshot_to(&self, dest: &std::path::Path) -> Result<()> {
        let sqlite = self.backend.sqlite()?;
        let _turn = self.snapshot_turn().await;
        sqlx::query(sqlx::AssertSqlSafe(vacuum_into(dest)))
            .execute(&sqlite.snapshotter)
            .await?;
        Ok(())
    }

    /// The maintenance turn for a snapshot, once it is free.
    async fn snapshot_turn(&self) -> tokio::sync::OwnedMutexGuard<()> {
        if let Some(turn) = self.try_maintenance_turn() {
            return turn;
        }
        // A vacuum of a large database can take minutes: say why the
        // backup is not copying yet.
        tracing::info!("database snapshot waiting for database maintenance to finish");
        Arc::clone(&self.maintenance).lock_owned().await
    }

    /// Writes the database, as it is at one moment, into a new SQLite file at
    /// `dest` for a backup archive of a server of `build`. On SQLite that is
    /// [`Database::snapshot_to`]. On PostgreSQL every table is copied and read
    /// back, on a connection of its own, while reads and writes go on; it takes
    /// the maintenance turn as well.
    ///
    /// # Errors
    /// As [`Database::snapshot_to`], and on PostgreSQL as
    /// [`postgres_to_sqlite`](crate::copy::postgres_to_sqlite).
    pub async fn backup_to(&self, dest: &std::path::Path, build: &str) -> Result<()> {
        let options = match &self.writer {
            Pool::Sqlite(_) => return self.snapshot_to(dest).await,
            Pool::Postgres(writer) | Pool::PostgresWriter(writer) => writer.connect_options(),
        };
        let turn = self.snapshot_turn().await;
        if self.is_closed() {
            return Err(sqlx::Error::PoolClosed.into());
        }
        let (dest, build) = (dest.to_owned(), build.to_owned());
        let runtime = tokio::runtime::Handle::current();
        // Off the workers, which answer requests: it hashes every value it copies.
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            runtime.block_on(crate::copy::archive::snapshot(&options, &dest, &build))
        })
        .await
        .map_err(|error| sqlx::Error::Io(std::io::Error::other(error)))?
    }

    /// The bytes that the tables in Ferrofin's schema of a PostgreSQL database
    /// take there, with their indexes and the long values stored apart from
    /// them, and 0 on SQLite.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the query fails.
    pub async fn postgres_table_bytes(&self) -> Result<i64> {
        let (Pool::Postgres(pool) | Pool::PostgresWriter(pool)) = &self.pool else {
            return Ok(0);
        };
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(SUM(pg_total_relation_size(t.oid)), 0)::bigint
             FROM pg_class AS t
             JOIN pg_namespace AS n ON n.oid = t.relnamespace AND n.nspname = current_schema()
             WHERE t.relkind = 'r'",
        )
        .fetch_one(pool)
        .await?)
    }

    /// The database's maintenance turn when it is free, `None` while a
    /// snapshot or another maintenance pass holds it. A vacuum and a truncating checkpoint
    /// (`OptimizeDatabaseTask`) take it for their whole pass, and
    /// [`Database::snapshot_to`] waits for it. A snapshot holds a read
    /// transaction for the whole copy. A truncating checkpoint would wait
    /// for that read through the busy timeout while holding the one writer,
    /// and every write would queue behind it. A vacuum would grow the WAL
    /// by the database's size, which no checkpoint can reclaim until the
    /// snapshot ends.
    #[must_use]
    pub fn try_maintenance_turn(&self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        Arc::clone(&self.maintenance).try_lock_owned().ok()
    }

    /// Snapshots a file-backed database once, before a boot repair rewrites
    /// what users made (as a table-rebuild migration snapshots the file to
    /// `<db>.pre-00NN`): to `<db>` with its extension set to `extension`
    /// (`"db.pre-rehome"` → `jellyfin.db.pre-rehome`), through
    /// [`Database::snapshot_to`]. Returns the path written — `None` for an
    /// in-memory database or when that snapshot already exists (an earlier
    /// boot's, the file as it was before the first attempt).
    ///
    /// The snapshot is written under a temporary name and only renamed into
    /// place once it is complete and on disk (`publish_snapshot`), so an
    /// existing one is never a copy a full disk or a kill cut short. Something
    /// other than a file on the snapshot's name (a directory) is no snapshot:
    /// the rename onto it fails, and so does the repair, rather than run with
    /// none.
    ///
    /// # Errors
    /// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the snapshot fails,
    /// or [`DbError::Backup`](crate::DbError::Backup) if it cannot be flushed
    /// or renamed into place, and [`DbError::SqliteOnly`] when the database is
    /// not SQLite.
    pub async fn snapshot_once(&self, extension: &str) -> Result<Option<std::path::PathBuf>> {
        let Some(path) = &self.backend.sqlite()?.file_path else {
            return Ok(None);
        };
        let backup = path.with_extension(extension);
        if backup.is_file() {
            log_kept_snapshot(&backup);
            return Ok(None);
        }
        let partial = start_snapshot(&backup)?;
        let written = match self.snapshot_to(&partial).await {
            Ok(()) => publish_snapshot(&partial, &backup),
            Err(error) => Err(error),
        };
        abandon_on_error(&partial, written)?;
        Ok(Some(backup))
    }
}

/// The exact `__EFMigrationsHistory` migration-id set a Jellyfin 10.11.8
/// server leaves behind (68 rows). Captured from a real `jellyfin/jellyfin:10.11.8`.
const JELLYFIN_10_11_8_MIGRATIONS: [&str; 68] = [
    "20200514181226_AddActivityLog",
    "20200613202153_AddUsers",
    "20200728005145_AddDisplayPreferences",
    "20200905220533_FixDisplayPreferencesIndex",
    "20201004171403_AddMaxActiveSessions",
    "20201204223655_AddCustomDisplayPreferences",
    "20210320181425_AddIndexesAndCollations",
    "20210407110544_NullableCustomPrefValue",
    "20210814002109_AddDevices",
    "20221022080052_AddIndexActivityLogsDateCreated",
    "20230526173516_RemoveEasyPassword",
    "20230626233818_AddTrickplayInfos",
    "20230923170422_UserCastReceiver",
    "20240729140605_AddMediaSegments",
    "20240928082930_MarkSegmentProviderIdNonNullable",
    "20241020103111_LibraryDbMigration",
    "20241111131257_AddedCustomDataKey",
    "20241111135439_AddedCustomDataKeyKey",
    "20241112152323_FixAncestorIdConfig",
    "20241112232041_FixMediaStreams",
    "20241112234144_FixMediaStreams2",
    "20241113133548_EnforceUniqueItemValue",
    "20250202021306_FixedCollation",
    "20250204092455_MakeStartEndDateNullable",
    "20250214031148_ChannelIdGuid",
    "20250326065026_AddInheritedParentalRatingSubValue",
    "20250327101120_AddKeyframeData",
    "20250327171413_AddHdr10PlusFlag",
    "20250331182844_FixAttachmentMigration",
    "20250401142247_FixAncestors",
    "20250405075612_FixItemValuesIndices",
    "20250420000000_CreateNetworkConfiguration",
    "20250420010000_MigrateNetworkConfiguration",
    "20250420020000_MigrateMusicBrainzTimeout",
    "20250420030000_MigrateEncodingOptions",
    "20250420040000_RenameEnableGroupingIntoCollections",
    "20250420050000_DisableTranscodingThrottling",
    "20250420060000_CreateUserLoggingConfigFile",
    "20250420070000_MigrateActivityLogDb",
    "20250420080000_RemoveDuplicateExtras",
    "20250420090000_AddDefaultPluginRepository",
    "20250420100000_MigrateUserDb",
    "20250420110000_ReaddDefaultPluginRepository",
    "20250420120000_MigrateDisplayPreferencesDb",
    "20250420130000_RemoveDownloadImagesInAdvance",
    "20250420140000_MigrateAuthenticationDb",
    "20250420150000_FixPlaylistOwner",
    "20250420160000_AddDefaultCastReceivers",
    "20250420170000_UpdateDefaultPluginRepository",
    "20250420180000_FixAudioData",
    "20250420190000_RemoveDuplicatePlaylistChildren",
    "20250420193000_MigrateLibraryDbCompatibilityCheck",
    "20250420200000_MigrateLibraryDb",
    "20250420210000_MoveExtractedFiles",
    "20250420220000_MigrateRatingLevels",
    "20250420230000_MoveTrickplayFiles",
    "20250420230000_RefreshInternalDateModified",
    "20250421000000_MigrateKeyframeData",
    "20250609115616_DetachUserDataInsteadOfDelete",
    "20250618010000_MigrateLibraryUserData",
    "20250620180000_FixDates",
    "20250622170802_BaseItemImageInfoDateModifiedNullable",
    "20250714044826_ResetJournalMode",
    "20250730215000_ReseedFolderFlag",
    "20250913211637_AddProperParentChildRelationBaseItemWithCascade",
    "20250925203415_ExtendPeopleMapKey",
    "20251009200000_CleanMusicArtist",
    "20260206200000_FixLibrarySubtitleDownloadLanguages",
];

/// The exact `__EFMigrationsHistory` migration-id set a Jellyfin 12.0.0 server
/// leaves behind (102 rows: the 68 above plus 12.0's 34). Captured from the
/// fixture in `tests/data/jellyfin-12.0-schema.sql`'s source database after
/// one `jellyfin/jellyfin:12.0` boot.
const JELLYFIN_12_0_MIGRATIONS: [&str; 102] = [
    "20200514181226_AddActivityLog",
    "20200613202153_AddUsers",
    "20200728005145_AddDisplayPreferences",
    "20200905220533_FixDisplayPreferencesIndex",
    "20201004171403_AddMaxActiveSessions",
    "20201204223655_AddCustomDisplayPreferences",
    "20210320181425_AddIndexesAndCollations",
    "20210407110544_NullableCustomPrefValue",
    "20210814002109_AddDevices",
    "20221022080052_AddIndexActivityLogsDateCreated",
    "20230526173516_RemoveEasyPassword",
    "20230626233818_AddTrickplayInfos",
    "20230923170422_UserCastReceiver",
    "20240729140605_AddMediaSegments",
    "20240928082930_MarkSegmentProviderIdNonNullable",
    "20241020103111_LibraryDbMigration",
    "20241111131257_AddedCustomDataKey",
    "20241111135439_AddedCustomDataKeyKey",
    "20241112152323_FixAncestorIdConfig",
    "20241112232041_FixMediaStreams",
    "20241112234144_FixMediaStreams2",
    "20241113133548_EnforceUniqueItemValue",
    "20250202021306_FixedCollation",
    "20250204092455_MakeStartEndDateNullable",
    "20250214031148_ChannelIdGuid",
    "20250326065026_AddInheritedParentalRatingSubValue",
    "20250327101120_AddKeyframeData",
    "20250327171413_AddHdr10PlusFlag",
    "20250331182844_FixAttachmentMigration",
    "20250401142247_FixAncestors",
    "20250405075612_FixItemValuesIndices",
    "20250420000000_CreateNetworkConfiguration",
    "20250420010000_MigrateNetworkConfiguration",
    "20250420020000_MigrateMusicBrainzTimeout",
    "20250420030000_MigrateEncodingOptions",
    "20250420040000_RenameEnableGroupingIntoCollections",
    "20250420050000_DisableTranscodingThrottling",
    "20250420060000_CreateUserLoggingConfigFile",
    "20250420070000_MigrateActivityLogDb",
    "20250420080000_RemoveDuplicateExtras",
    "20250420090000_AddDefaultPluginRepository",
    "20250420100000_MigrateUserDb",
    "20250420110000_ReaddDefaultPluginRepository",
    "20250420120000_MigrateDisplayPreferencesDb",
    "20250420130000_RemoveDownloadImagesInAdvance",
    "20250420140000_MigrateAuthenticationDb",
    "20250420150000_FixPlaylistOwner",
    "20250420160000_AddDefaultCastReceivers",
    "20250420170000_UpdateDefaultPluginRepository",
    "20250420180000_FixAudioData",
    "20250420190000_RemoveDuplicatePlaylistChildren",
    "20250420193000_MigrateLibraryDbCompatibilityCheck",
    "20250420200000_MigrateLibraryDb",
    "20250420210000_MoveExtractedFiles",
    "20250420220000_MigrateRatingLevels",
    "20250420230000_MoveTrickplayFiles",
    "20250420230000_RefreshInternalDateModified",
    "20250421000000_MigrateKeyframeData",
    "20250609115616_DetachUserDataInsteadOfDelete",
    "20250618010000_MigrateLibraryUserData",
    "20250620180000_FixDates",
    "20250622170802_BaseItemImageInfoDateModifiedNullable",
    "20250714044826_ResetJournalMode",
    "20250730215000_ReseedFolderFlag",
    "20250913211637_AddProperParentChildRelationBaseItemWithCascade",
    "20250925203415_ExtendPeopleMapKey",
    "20251009200000_CleanMusicArtist",
    "20260113102337_AddLinkedChildrenTable",
    "20260113120000_MigrateLinkedChildren",
    "20260113203012_ChangeOwnerIdToGuid",
    "20260113230000_CleanupOrphanedExtras",
    "20260113233000_AddForeignKeyToOwnerId",
    "20260113233500_DropExtraIdsColumn",
    "20260115120000_FixIncorrectOwnerIdRelationships",
    "20260116114245_AddLatestItemsDateCreatedIndexes",
    "20260118182305_AddIndicesToImageInfo",
    "20260130232147_AddBaseItemNameIndex",
    "20260206200000_FixLibrarySubtitleDownloadLanguages",
    "20260206224832_IndexOptimizations",
    "20260215201634_ChangePrimaryVersionIdToGuid",
    "20260302090000_MigrateRatingLevels",
    "20260308123920_AddTypeCleanNameIndex",
    "20260504075755_AddPartialIndexForItemCounts",
    "20260508120000_MergeDuplicateMusicArtists",
    "20260508130000_MergeDuplicatePeople",
    "20260522092303_AddNormalizedUsername",
    "20260522092304_UpdateNormalizedUsername",
    "20260524120336_AddUniqueNormalizedUsernameIndex",
    "20260525010000_CleanupOrphanedExternalData",
    "20260531160000_DisableLegacyAuthorization",
    "20260610120000_RefreshCleanNamesAndValues",
    "20260722120000_RefreshForcedSortNames",
    "20260723111547_AllowDuplicatePlaylistChildren",
    "20260724185102_AddPrimaryVersionIdIndex",
    "20260728170000_AddPeopleNameLowerIndex",
    "20260728182152_AddPeopleItemMapCoveringIndex",
    "20260729120000_RestorePlaylistChildrenFromMetadata",
    "20260812050902_AddMediaStreamFilterIndex",
    "20260815063607_RemoveOrphanedUserPermissionsAndPreferences",
    "20260821120000_RecomputeSeriesPresentationKey",
    "20260825200000_ConsolidateLocalizedUserViews",
    "20260831100000_EnableLocalSimilarityProviders",
];

/// The three ids Jellyfin 10.11.10 and 10.11.11 add on top of
/// [`JELLYFIN_10_11_8_MIGRATIONS`] (10.11.9 adds none): the `NormalizedUsername`
/// column, its backfill and its unique index — exactly what Ferrofin's `0030`
/// creates, so that generation baselines `0030` as well.
const JELLYFIN_10_11_X_ADDITIVE_MIGRATIONS: [&str; 3] = [
    "20260522092303_AddNormalizedUsername",
    "20260522092304_UpdateNormalizedUsername",
    "20260524120336_AddUniqueNormalizedUsernameIndex",
];

/// The three code-migration ids Jellyfin 12.1 adds on top of
/// [`JELLYFIN_12_0_MIGRATIONS`] (no EF schema migration: the 12.1 schema is
/// 12.0's byte for byte). Captured from `jellyfin/jellyfin:12.1` booted on
/// the 10.11.8 fixture (104 ids) and on the 12.0 fixture (105 ids).
const JELLYFIN_12_1_ADDITIVE_MIGRATIONS: [&str; 3] = [
    "20260908120000_RepairAlternateVersionLinks",
    "20260910120000_MigrateRatingLevels",
    "20260911120000_StripEmbeddedLinkedChildren",
];

/// The 10.11-era code routines 12.0 retired, which a 12.x database may or may not
/// carry. Jellyfin records a routine's id only while the routine exists in its code
/// base, and never deletes a history row: a database upgraded from 10.11 keeps both
/// ids, while a fresh 12.0, 12.1 or 12.2 install never records them (captured from
/// the portable 12.0/12.1/12.2 tarballs booted on empty directories: 100, 102 and
/// 105 ids, each its generation's set without these two). 12.0 removed
/// `RemoveDuplicatePlaylistChildren` and re-dated `MigrateRatingLevels`.
const JELLYFIN_12_0_OPTIONAL_MIGRATIONS: [&str; 2] = [
    "20250420190000_RemoveDuplicatePlaylistChildren",
    "20250420220000_MigrateRatingLevels",
];

/// The ids a 12.1 database may or may not carry: the retired routines of
/// [`JELLYFIN_12_0_OPTIONAL_MIGRATIONS`], and 12.0's `MigrateRatingLevels`,
/// which 12.1 re-dated — a database upgraded 12.0 → 12.1 carries it, one that
/// went 10.11 → 12.1 or was installed fresh on 12.1 never sees it.
const JELLYFIN_12_1_OPTIONAL_MIGRATIONS: [&str; 3] = [
    "20250420190000_RemoveDuplicatePlaylistChildren",
    "20250420220000_MigrateRatingLevels",
    "20260302090000_MigrateRatingLevels",
];

/// The ids Jellyfin 12.2 records on top of [`JELLYFIN_12_0_MIGRATIONS`]: 12.1's two
/// surviving routines plus 12.2's four (`HarmonizeConflictingUserData`,
/// `FixNullEncoderPreset`, the re-dated `MigrateRatingLevels`, and the
/// `MakeOwnerIdIndexesPartial` schema migration that `0040` ports). Derived from the
/// v12.2 C# and confirmed by a fresh `jellyfin_12.2` install (2026-10-12), which
/// records these six on top of 12.0's set, less 12.0's re-dated `MigrateRatingLevels`
/// (optional here); the 107/108/109 counts on the
/// 10.11, 12.0 and 12.1 upgrade routes are confirmed by the adoption fixtures.
const JELLYFIN_12_2_ADDITIVE_MIGRATIONS: [&str; 6] = [
    "20260908120000_RepairAlternateVersionLinks",
    "20260911120000_StripEmbeddedLinkedChildren",
    "20260912120000_HarmonizeConflictingUserData",
    "20260915104305_FixNullEncoderPreset",
    "20260915120000_MigrateRatingLevels",
    "20261002210711_MakeOwnerIdIndexesPartial",
];

/// The ids a 12.2 database may or may not carry: the retired routines of
/// [`JELLYFIN_12_0_OPTIONAL_MIGRATIONS`], and the older `MigrateRatingLevels` ids —
/// 12.2 re-dated the routine again, so an install that passed through 12.0 keeps
/// `20260302…` and one that passed through 12.1 keeps `20260910…`; one upgraded
/// straight from 10.11, or installed fresh on 12.2, has neither.
const JELLYFIN_12_2_OPTIONAL_MIGRATIONS: [&str; 4] = [
    "20250420190000_RemoveDuplicatePlaylistChildren",
    "20250420220000_MigrateRatingLevels",
    "20260302090000_MigrateRatingLevels",
    "20260910120000_MigrateRatingLevels",
];

/// A Jellyfin schema generation Ferrofin adopts in place.
///
/// Adoption is gated on the **exact** `__EFMigrationsHistory` id set a real
/// server of that release leaves behind, once its `optional_ids` (re-dated or
/// retired routines a given install may or may not have recorded) are set
/// aside — anything newer, older or partial is
/// refused rather than half-adopted. `baselined_versions` are the Ferrofin
/// migrations whose *shape* the database already has, or whose data change it
/// must not get (`0010`, `0054`), recorded as applied without executing; every other
/// migration runs.
#[derive(Debug, Clone, Copy)]
pub struct JellyfinGeneration {
    /// The release name, as shown in logs and errors (`"10.11.8"`, `"10.11.11"`,
    /// `"12.0.0"`, `"12.1.0"`, `"12.2.0"`).
    pub name: &'static str,
    /// The EF migration-id set of that release (with [`Self::additional_ids`]).
    pub migration_ids: &'static [&'static str],
    /// Ids a point release added on top of `migration_ids` (10.11.10/11 over
    /// 10.11.8, 12.1 and 12.2 over 12.0); empty for a release captured whole.
    pub additional_ids: &'static [&'static str],
    /// Ids that may or may not be present. Jellyfin records a code routine's id
    /// only while that routine is in its code base and never deletes a history
    /// row, so an install upgraded through an older release keeps ids a fresh
    /// install of this one never gets: routines this release (or an earlier one
    /// in its line) retired, and the old ids of routines it re-dated.
    pub optional_ids: &'static [&'static str],
    /// Ferrofin migrations baselined (recorded, never run) for that generation.
    pub baselined_versions: &'static [i64],
}

/// The generations Ferrofin adopts. `0001`–`0007` are the 10.11.8 shape every
/// generation already has; `0010` (which dates the played rows an early
/// Ferrofin left undated) is baselined everywhere, because Jellyfin leaves a
/// played row undated on purpose (`Video.PropagatePlayedState`, a
/// `Played`-only `POST /UserItems/{id}/UserData`) and the adoption time is no
/// play date; so is `0054` (which clears the resume positions builds before
/// v1.4.0 saved for songs and some video extras), because a Jellyfin database
/// holds one only where a client set it through that endpoint, and Jellyfin
/// keeps it; `0030` (the `NormalizedUsername` column and index)
/// is baselined wherever the database already owns it, `0032` (the 12.0
/// shape) for 12.0, 12.1 and 12.2, and `0040` (12.2's partial `OwnerId`
/// indexes) for 12.2 only. `0031`, `0033`, `0034`, `0039`, `0041`, `0042` and
/// `0043` are never baselined: they are data-only or Ferrofin-side convergence and must run
/// on every path, as must the Ferrofin-own `0035`–`0038`. A 12.x generation
/// matches both an upgraded install and a fresh one (see
/// [`JellyfinGeneration::optional_ids`]); `0041` gives a fresh install the one
/// index it lacks. Releases that share a set share the name: 10.11.9 logs
/// `10.11.8`, and 12.3 and 12.4, which add no migration, log `12.2.0`.
pub const JELLYFIN_GENERATIONS: [JellyfinGeneration; 5] = [
    JellyfinGeneration {
        name: "10.11.8",
        migration_ids: &JELLYFIN_10_11_8_MIGRATIONS,
        additional_ids: &[],
        optional_ids: &[],
        baselined_versions: &[1, 2, 3, 4, 5, 6, 7, 10, 54],
    },
    JellyfinGeneration {
        name: "10.11.11",
        migration_ids: &JELLYFIN_10_11_8_MIGRATIONS,
        additional_ids: &JELLYFIN_10_11_X_ADDITIVE_MIGRATIONS,
        optional_ids: &[],
        baselined_versions: &[1, 2, 3, 4, 5, 6, 7, 10, 30, 54],
    },
    JellyfinGeneration {
        name: "12.0.0",
        migration_ids: &JELLYFIN_12_0_MIGRATIONS,
        additional_ids: &[],
        optional_ids: &JELLYFIN_12_0_OPTIONAL_MIGRATIONS,
        baselined_versions: &[1, 2, 3, 4, 5, 6, 7, 10, 30, 32, 54],
    },
    JellyfinGeneration {
        name: "12.1.0",
        migration_ids: &JELLYFIN_12_0_MIGRATIONS,
        additional_ids: &JELLYFIN_12_1_ADDITIVE_MIGRATIONS,
        optional_ids: &JELLYFIN_12_1_OPTIONAL_MIGRATIONS,
        baselined_versions: &[1, 2, 3, 4, 5, 6, 7, 10, 30, 32, 54],
    },
    JellyfinGeneration {
        name: "12.2.0",
        migration_ids: &JELLYFIN_12_0_MIGRATIONS,
        additional_ids: &JELLYFIN_12_2_ADDITIVE_MIGRATIONS,
        optional_ids: &JELLYFIN_12_2_OPTIONAL_MIGRATIONS,
        baselined_versions: &[1, 2, 3, 4, 5, 6, 7, 10, 30, 32, 40, 54],
    },
];

impl JellyfinGeneration {
    /// The sorted id set a database of this release must carry — everything
    /// but the optional ids.
    fn ids(&self) -> Vec<&'static str> {
        let mut ids: Vec<&str> = self
            .migration_ids
            .iter()
            .chain(self.additional_ids)
            .filter(|id| !self.optional_ids.contains(id))
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Whether `applied` (sorted) is this release: exactly [`Self::ids`] once
    /// the optional ids are set aside.
    fn matches(&self, applied: &[String]) -> bool {
        applied
            .iter()
            .map(String::as_str)
            .filter(|a| !self.optional_ids.contains(a))
            .eq(self.ids())
    }
}

/// The generation whose id set equals `applied` (sorted), if any.
pub(crate) fn match_generation(applied: &[String]) -> Option<&'static JellyfinGeneration> {
    JELLYFIN_GENERATIONS.iter().find(|g| g.matches(applied))
}

/// The refusal for an EF history that matches no generation, reported against
/// the closest one so the message says what is actually off (one id short of
/// 12.0 reads as "12.0 minus X", not as "34 unknown ids on top of 10.11.8").
fn unsupported_generation(applied: &[String]) -> crate::DbError {
    let (closest, missing, extra) = JELLYFIN_GENERATIONS
        .iter()
        .map(|g| {
            let ids = g.ids();
            let missing: Vec<&str> = ids
                .iter()
                .filter(|e| !applied.iter().any(|a| a == *e))
                .copied()
                .collect();
            let extra: Vec<&str> = applied
                .iter()
                .filter(|a| !ids.contains(&a.as_str()) && !g.optional_ids.contains(&a.as_str()))
                .map(String::as_str)
                .collect();
            (g, missing, extra)
        })
        .min_by_key(|(_, m, e)| m.len() + e.len())
        .expect("at least one generation");
    let accepted: Vec<&str> = JELLYFIN_GENERATIONS.iter().map(|g| g.name).collect();
    crate::DbError::UnsupportedJellyfinDatabase {
        reason: format!(
            "its migration history matches no supported Jellyfin release \
             ({} applied; closest is {} with {} expected — missing: {missing:?}; \
             unknown: {extra:?}). Ferrofin adopts exactly these generations: {accepted:?} — \
             bring the database to one of them first (or restore a backup)",
            applied.len(),
            closest.name,
            closest.ids().len(),
        ),
    }
}

/// Which Jellyfin generation a database was adopted from, and whether the
/// one-shot membership import has run — the code-created `FerrofinAdoption`
/// row written in the same transaction as the baseline. `None` for a
/// Ferrofin-native database or one adopted before this bookkeeping existed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionState {
    /// The generation name (`"10.11.8"`, `"10.11.11"`, `"12.0.0"`, `"12.1.0"`,
    /// `"12.2.0"`).
    pub generation: String,
    /// Whether the playlist/collection membership import from `Data` JSON has run.
    pub membership_import_done: bool,
}

/// Adopts an existing Jellyfin SQLite database in place, if `conn` is one —
/// the drop-in path.
///
/// Detection: an `__EFMigrationsHistory` table with no `_sqlx_migrations`
/// alongside it. The applied EF migration-id set must match one
/// [`JellyfinGeneration`] **exactly** — anything newer, older, or partial is
/// refused loudly rather than half-adopted. On adoption the file is copied
/// aside once (`<db>.pre-ferrofin`); then, in **one transaction**, that
/// generation's `baselined_versions` are recorded in `_sqlx_migrations`
/// without executing (the database already has their shape, or must not get
/// their data change) and a
/// `FerrofinAdoption` row is written — the durable "this database was newly
/// adopted from generation X" fact the one-shot boot repairs key on. The
/// caller's normal `MIGRATOR.run` then applies everything else.
/// `__EFMigrationsHistory`/`__EFMigrationsLock` are never touched.
async fn adopt_jellyfin_database(
    conn: &mut sqlx::SqliteConnection,
    path: &std::path::Path,
) -> Result<()> {
    use sqlx::migrate::Migrate;

    let is_jellyfin: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '__EFMigrationsHistory'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if is_jellyfin.is_none() {
        return Ok(()); // Ferrofin-native (or fresh) database
    }
    let already_adopted: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if already_adopted.is_some() {
        return Ok(());
    }

    // Version gate: exactly one accepted generation, or refuse (never half-adopt).
    let applied: Vec<String> =
        sqlx::query_scalar(r#"SELECT "MigrationId" FROM "__EFMigrationsHistory" ORDER BY 1"#)
            .fetch_all(&mut *conn)
            .await?;
    let Some(generation) = match_generation(&applied) else {
        return Err(unsupported_generation(&applied));
    };

    // One-time safety copy. An earlier boot's is kept: it is complete, and it
    // is the file as that boot found it.
    let backup = path.with_extension("db.pre-ferrofin");
    if backup.is_file() {
        log_kept_snapshot(&backup);
    } else {
        copy_database_file(conn, path, &backup).await?;
    }

    // Baseline + adoption record, atomically: a crash between the two would
    // otherwise leave a database that later boots treat as "already adopted"
    // (the history table exists) with no record of where it came from.
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let result: Result<()> = async {
        conn.ensure_migrations_table(&MIGRATOR.table_name).await?;
        for migration in MIGRATOR.iter() {
            if !generation.baselined_versions.contains(&migration.version) {
                continue;
            }
            sqlx::query(
                "INSERT INTO _sqlx_migrations \
                 (version, description, installed_on, success, checksum, execution_time) \
                 VALUES (?1, ?2, CURRENT_TIMESTAMP, TRUE, ?3, 0)",
            )
            .bind(migration.version)
            .bind(&*migration.description)
            .bind(&*migration.checksum)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query(ADOPTION_TABLE_DDL).execute(&mut *conn).await?;
        sqlx::query(
            r#"INSERT INTO "FerrofinAdoption" ("Generation", "AdoptedAt", "MembershipImportDone")
               VALUES (?1, CURRENT_TIMESTAMP, 0)"#,
        )
        .bind(generation.name)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
    .await;
    match result {
        Ok(()) => {
            sqlx::query("COMMIT").execute(&mut *conn).await?;
        }
        Err(e) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Err(e);
        }
    }
    tracing::info!(
        database = %path.display(),
        backup = %backup.display(),
        generation = generation.name,
        baselined = ?generation.baselined_versions,
        "adopted an existing Jellyfin database in place"
    );
    Ok(())
}

/// [`Database::jellyfin_migration_applied`] on one connection, so a boot
/// repair can read it inside its own transaction.
pub(crate) async fn jellyfin_migration_applied(
    conn: &mut sqlx::SqliteConnection,
    migration_id: &str,
) -> Result<bool> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '__EFMigrationsHistory'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_none() {
        return Ok(false);
    }
    let applied: Option<i64> = sqlx::query_scalar(
        r#"SELECT 1 FROM "__EFMigrationsHistory" WHERE "MigrationId" = ?1 LIMIT 1"#,
    )
    .bind(migration_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(applied.is_some())
}

/// The code-created adoption record — like `_sqlx_migrations`, it lives
/// outside the migration chain (the `Ferrofin` prefix keeps it out of the
/// schema-conformance snapshot). One row, written with the baseline.
pub(crate) const ADOPTION_TABLE_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "FerrofinAdoption" (
    "Generation" TEXT NOT NULL,
    "AdoptedAt" TEXT NOT NULL,
    "MembershipImportDone" INTEGER NOT NULL DEFAULT 0
)"#;

/// The migrations that rebuild Jellyfin-owned tables (the 12-step SQLite
/// table-rebuild dance): `0007` (10.11.8 shape) and `0032` (12.0 shape), plus
/// `0044`, which deletes the rows of deleted users outright. The snapshot taken
/// before one of them first applies is kept for good — see
/// [`backup_before_migrations`].
const REBUILD_MIGRATIONS: &[i64] = &[7, 32, 44];

/// Snapshots the database file before the migration chain applies anything,
/// and returns the snapshot the caller deletes once the boot has passed.
///
/// Jellyfin copies its database aside whenever a migration is pending and
/// deletes the copy once they all applied
/// (`JellyfinMigrationService.PrepareSystemForMigration` and
/// `CleanupSystemAfterMigration`). So does this, on an existing file-backed
/// database (a fresh one, with no `_sqlx_migrations` yet, has nothing to keep):
/// - Before a [`REBUILD_MIGRATIONS`] entry, the riskiest thing a migration does
///   (one such rebuild once cascade-deleted every user's data, `cbc983f`), the
///   copy is kept for good as the way back: `<db>.pre-00NN`, named after the
///   first one still to run, so it is the file as it was before any of them
///   touched it. A copy that cannot be written refuses the open.
/// - Otherwise the copy is `<db>.pre-<first pending version>`, returned for the
///   caller to delete once this boot's migrations and [`foreign_key_check`]
///   passed; a boot that fails keeps it. Upstream stops its startup when that
///   copy fails; this only warns, so a full disk never blocks an upgrade (owner
///   decision, 2026-10-25).
///
/// The first attempt wins: an existing snapshot of that name is kept as an
/// earlier boot left it (complete, see [`publish_snapshot`]), because a retry
/// after a boot that committed part of the chain must not replace the file as
/// it was before it. A boot that keeps failing therefore writes one copy, not
/// one per attempt.
async fn backup_before_migrations(
    conn: &mut sqlx::SqliteConnection,
    path: &std::path::Path,
) -> Result<Option<std::path::PathBuf>> {
    let has_history: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if has_history.is_none() {
        return Ok(None); // fresh database — nothing worth snapshotting
    }
    let applied: std::collections::HashSet<i64> =
        sqlx::query_scalar(r#"SELECT version FROM "_sqlx_migrations""#)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let Some(first) = MIGRATOR
        .iter()
        .map(|m| m.version)
        .find(|version| !applied.contains(version))
    else {
        return Ok(None);
    };
    let rebuild = REBUILD_MIGRATIONS
        .iter()
        .copied()
        .find(|version| !applied.contains(version));
    let version = rebuild.unwrap_or(first);
    let backup = path.with_extension(format!("db.pre-{version:04}"));
    if backup.is_file() {
        log_kept_snapshot(&backup);
        return Ok(None);
    }
    match copy_database_file(conn, path, &backup).await {
        Ok(()) if rebuild.is_some() => {
            tracing::info!(
                backup = %backup.display(),
                migration = version,
                "database snapshot taken before a table-rebuilding or row-deleting migration"
            );
            Ok(None)
        }
        Ok(()) => {
            tracing::info!(
                backup = %backup.display(),
                migration = version,
                "database snapshot taken before migrating"
            );
            Ok(Some(backup))
        }
        Err(error) if rebuild.is_some() => Err(error),
        Err(error) => {
            // Nothing was on the name before this attempt, so a file there now
            // is a copy whose rename went through before a later step failed;
            // nothing would ever delete it.
            if backup.is_file() {
                let _ = std::fs::remove_file(&backup);
            }
            tracing::warn!(
                backup = %backup.display(),
                migration = version,
                error = %error,
                "could not snapshot the database before migrating; migrating without that copy"
            );
            Ok(None)
        }
    }
}

/// Deletes the snapshot [`backup_before_migrations`] took for this boot, once
/// the migrations and the integrity check passed, as Jellyfin's
/// `CleanupSystemAfterMigration` does. A file that will not go is left for the
/// operator, with a warning.
fn discard_snapshot(snapshot: &std::path::Path) {
    match std::fs::remove_file(snapshot) {
        Ok(()) => tracing::info!(
            backup = %snapshot.display(),
            "database migrated: deleted the snapshot taken before it"
        ),
        Err(error) => tracing::warn!(
            backup = %snapshot.display(),
            error = %error,
            "database migrated, but the snapshot taken before it could not be deleted"
        ),
    }
}

/// Copies the database file to `backup`, on the migration connection before
/// the pools open.
///
/// The write-ahead log is folded into the main file first, so a byte-for-byte
/// copy is complete. That checkpoint cannot finish while another process holds
/// a read transaction on the file (Jellyfin still running on it, a database
/// browser, the previous pod of a rolling update): `wal_checkpoint` then
/// reports itself busy instead of failing, and a file copy would miss the
/// commits still in the log. The copy is then a `VACUUM INTO`, which reads one
/// consistent view, log included, and waits for no other process; a warning
/// says why. Refusing the boot instead could leave a rolling update waiting
/// forever on a pod that never becomes ready (owner decision, 2026-10-25).
///
/// A finished checkpoint does not hold that process back. It can commit while
/// the file is being copied, and its automatic checkpoint then writes into the
/// file under the copy, which ends up with some pages from before and some from
/// after: a corrupt database that nothing reports. Every commit puts frames in
/// the log the checkpoint just emptied, so a log that is not empty when the copy
/// ends means the copy cannot be trusted, and it is taken again the same way.
/// (Only a `TRUNCATE` checkpoint of its own would empty the log again, which a
/// running server takes at the end of its database optimization task.)
async fn copy_database_file(
    conn: &mut sqlx::SqliteConnection,
    path: &std::path::Path,
    backup: &std::path::Path,
) -> Result<()> {
    copy_database_file_with(conn, path, backup, async |from, to| {
        std::fs::copy(from, to).map(drop)
    })
    .await
}

/// [`copy_database_file`], with the byte-for-byte file copy passed in.
async fn copy_database_file_with(
    conn: &mut sqlx::SqliteConnection,
    path: &std::path::Path,
    backup: &std::path::Path,
    copy_file: impl AsyncFnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> Result<()> {
    let partial = start_snapshot(backup)?;
    let written = async {
        // (busy, frames in the log, frames checkpointed); both counts are -1
        // when the database is not in WAL mode.
        let (busy, log, checkpointed): (i64, i64, i64) =
            sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
                .fetch_one(&mut *conn)
                .await?;
        let distrusted = if busy == 0 && log == checkpointed {
            copy_file(path, &partial)
                .await
                .map_err(|source| crate::DbError::Backup {
                    path: backup.display().to_string(),
                    source,
                })?;
            (!log_is_empty(path)).then_some(
                "another process wrote to the database during the copy, which may hold half of a checkpoint",
            )
        } else {
            Some(
                "another process has the database open, so its write-ahead log could not be folded in",
            )
        };
        if let Some(cause) = distrusted {
            tracing::warn!(
                database = %path.display(),
                backup = %backup.display(),
                log_frames = log,
                checkpointed_frames = checkpointed,
                cause,
                "copying the database with VACUUM INTO instead of the file"
            );
            // `VACUUM INTO` refuses a file that is already there.
            start_snapshot(backup)?;
            sqlx::query(sqlx::AssertSqlSafe(vacuum_into(&partial)))
                .execute(&mut *conn)
                .await?;
        }
        publish_snapshot(&partial, backup)
    }
    .await;
    abandon_on_error(&partial, written)
}

/// Whether the write-ahead log of the database at `path` holds nothing, as a
/// finished `wal_checkpoint(TRUNCATE)` leaves it. A log that cannot be looked at
/// counts as holding something: the caller then takes the safe way.
fn log_is_empty(path: &std::path::Path) -> bool {
    let mut log = path.as_os_str().to_owned();
    log.push("-wal");
    match std::fs::metadata(log) {
        Ok(metadata) => metadata.len() == 0,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// The temporary name a snapshot is written under until it is complete
/// (`backup` with `.partial` appended), after removing whatever an earlier,
/// interrupted attempt left there.
pub(crate) fn start_snapshot(backup: &std::path::Path) -> Result<std::path::PathBuf> {
    let mut partial = backup.as_os_str().to_owned();
    partial.push(".partial");
    let partial = std::path::PathBuf::from(partial);
    // Removed, or nothing there: either way the name is free.
    match std::fs::remove_file(&partial) {
        Err(source) if source.kind() != std::io::ErrorKind::NotFound => {
            Err(crate::DbError::Backup {
                path: partial.display().to_string(),
                source,
            })
        }
        _ => Ok(partial),
    }
}

/// Gives a complete snapshot its name: flushes `partial` to disk (SQLite does
/// not sync a `VACUUM INTO` file, and a plain copy sits in the page cache),
/// renames it to `backup` and flushes the directory, so the name survives a
/// crash. Until then only `partial` exists, so a snapshot that a full disk or a
/// kill cut short is never taken for a complete one: the next attempt removes
/// it and starts over.
pub(crate) fn publish_snapshot(partial: &std::path::Path, backup: &std::path::Path) -> Result<()> {
    let failed = |source| crate::DbError::Backup {
        path: backup.display().to_string(),
        source,
    };
    // A handle opened for writing: Windows will not flush a read-only one.
    std::fs::OpenOptions::new()
        .write(true)
        .open(partial)
        .and_then(|file| file.sync_all())
        .map_err(failed)?;
    std::fs::rename(partial, backup).map_err(failed)?;
    sync_parent_dir(backup).map_err(failed)
}

/// Passes `written` through, removing the half-written `partial` first when
/// it failed: a copy cut short by a full disk must not keep holding the space
/// the migrations after it need.
pub(crate) fn abandon_on_error<T>(partial: &std::path::Path, written: Result<T>) -> Result<T> {
    if written.is_err()
        && let Err(error) = std::fs::remove_file(partial)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(
            path = %partial.display(),
            error = %error,
            "could not remove a half-written database snapshot"
        );
    }
    written
}

/// Flushes the directory holding `path`, so a rename into it survives a crash.
#[cfg(unix)]
fn sync_parent_dir(path: &std::path::Path) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::File::open(dir)?.sync_all()
}

/// Only Unix can open a directory to flush it; elsewhere the rename is left to
/// the filesystem.
#[cfg(not(unix))]
fn sync_parent_dir(_: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// Says that a snapshot an earlier boot took was kept, so the log never passes
/// it off as a copy of the database as it is now. It is trusted by its name,
/// even if it is another database's that was moved into this folder (owner
/// decision, 2026-10-25).
fn log_kept_snapshot(backup: &std::path::Path) {
    tracing::info!(
        backup = %backup.display(),
        "kept the database snapshot an earlier boot took; it is the file as that boot found it, not a copy taken now"
    );
}

/// The `VACUUM INTO` statement that writes a copy of the database to `dest`,
/// its quotes doubled for the SQL string literal.
pub(crate) fn vacuum_into(dest: &std::path::Path) -> String {
    let dest = dest.to_string_lossy().replace('\'', "''");
    format!("VACUUM INTO '{dest}'")
}

/// What a database file records about the migrations applied to it, as read
/// by [`inspect_migration_history`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationHistory {
    /// The file does not exist.
    Missing,
    /// The file has neither Ferrofin's `_sqlx_migrations` nor Jellyfin's
    /// `__EFMigrationsHistory` table — an empty (0-byte) file included.
    NoHistory,
    /// A history table exists but records no migration.
    Empty,
    /// At least one applied migration is recorded.
    Recorded,
}

/// Reads the migration history of the database file at `path` without
/// creating, adopting or migrating it.
///
/// The existence check comes first because opening a missing SQLite database
/// creates an empty file. A file that exists is opened without creating or
/// migrating it and without changing its journal mode, and only queried — but
/// SQLite may still checkpoint a WAL database's `-wal` file into it on close.
/// Either history table counts: `_sqlx_migrations` for a database Ferrofin
/// has opened, `__EFMigrationsHistory` for a Jellyfin database not yet adopted.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) if the existence check
/// fails or the file cannot be opened or read as a SQLite database.
pub async fn inspect_migration_history(path: &std::path::Path) -> Result<MigrationHistory> {
    use sqlx::ConnectOptions as _;
    if !path.try_exists().map_err(sqlx::Error::Io)? {
        return Ok(MigrationHistory::Missing);
    }
    // On a set-up server this is the first SQLite open of the process.
    init_sqlite();
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .connect()
        .await?;
    let history = read_migration_history(&mut conn).await;
    sqlx::Connection::close(conn).await?;
    history
}

/// [`inspect_migration_history`] over an open connection.
async fn read_migration_history(conn: &mut sqlx::SqliteConnection) -> Result<MigrationHistory> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' \
         AND name IN ('_sqlx_migrations', '__EFMigrationsHistory')",
    )
    .fetch_all(&mut *conn)
    .await?;
    if tables.is_empty() {
        return Ok(MigrationHistory::NoHistory);
    }
    for table in &tables {
        let count_query = if table == "_sqlx_migrations" {
            r#"SELECT COUNT(*) FROM "_sqlx_migrations""#
        } else {
            r#"SELECT COUNT(*) FROM "__EFMigrationsHistory""#
        };
        let applied: i64 = sqlx::query_scalar(count_query)
            .fetch_one(&mut *conn)
            .await?;
        if applied > 0 {
            return Ok(MigrationHistory::Recorded);
        }
    }
    Ok(MigrationHistory::Empty)
}

/// How many migrations `_sqlx_migrations` records as applied (`0` when the
/// table does not exist yet — a fresh or Jellyfin-native database).
#[cfg(test)]
async fn applied_migration_count(conn: &mut sqlx::SqliteConnection) -> Result<i64> {
    let has_history: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if has_history.is_none() {
        return Ok(0);
    }
    Ok(
        sqlx::query_scalar(r#"SELECT COUNT(*) FROM "_sqlx_migrations""#)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// Runs `PRAGMA foreign_key_check` and fails the open when it reports rows.
///
/// This is the seatbelt on the `foreign_keys = OFF` migration connection: a
/// table-rebuild migration drops a parent table, and with enforcement off a
/// mistake there leaves dangling child rows instead of erroring. It runs on
/// **every** file-backed boot, not only on one that applied a migration: a
/// boot that failed the check must be followed by one that fails it again,
/// and a marker written after the migration committed would have its own
/// crash window. The scan is **O(rows × foreign keys)** — measured at 0.14 s
/// on a real 42k-item, 250 MB library — noise against a cold start.
async fn foreign_key_check(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    // Rows of `foreign_key_check` are (table, rowid, parent, fkid); count them per table.
    let rows: Vec<(String, String)> =
        sqlx::query_as(r#"SELECT "table", "parent" FROM pragma_foreign_key_check"#)
            .fetch_all(&mut *conn)
            .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut per_table = std::collections::BTreeMap::<String, usize>::new();
    for (table, parent) in &rows {
        *per_table.entry(format!("{table} → {parent}")).or_default() += 1;
    }
    let tables = per_table
        .iter()
        .map(|(table, n)| format!("{table}: {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(crate::DbError::MigrationIntegrity {
        violations: rows.len(),
        tables,
    })
}

/// Logs what migration `0044` deleted: the rows of users that no longer exist
/// and `AncestorIds` rows naming missing items, counted per table in the
/// temporary table the migration leaves on this connection (present only on
/// the boot that applied it). Drops that table.
async fn log_dangling_row_cleanup(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    let present: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM temp.sqlite_master WHERE name = 'FerrofinDanglingRowCleanup'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if present.is_none() {
        return Ok(());
    }
    let counts: Vec<(String, i64)> = sqlx::query_as(
        r#"SELECT "Table", "Rows" FROM temp."FerrofinDanglingRowCleanup" WHERE "Rows" > 0"#,
    )
    .fetch_all(&mut *conn)
    .await?;
    for (table, rows) in counts {
        tracing::info!(
            table,
            rows,
            "removed rows of a deleted user or item left behind by an earlier server"
        );
    }
    sqlx::query(r#"DROP TABLE temp."FerrofinDanglingRowCleanup""#)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Drops the planner statistics `ANALYZE` writes, `sqlite_stat1` and
/// `sqlite_stat4`, and says whether there were any. Ferrofin's plan pins and
/// `EXPLAIN QUERY PLAN` tests assume the planner has none. `0033` dropped
/// `sqlite_stat1` once, but the Optimize Database task's `PRAGMA optimize`
/// recreated both on every server that ran long enough, and a manual
/// `ANALYZE` would too, so this runs on every boot rather than as a
/// migration. Beside a previous version still running, a statistics table its
/// task writes after this ran stays until the next boot.
async fn drop_planner_statistics(conn: &mut sqlx::SqliteConnection) -> Result<bool> {
    let present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
         AND name IN ('sqlite_stat1', 'sqlite_stat4')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if present > 0 {
        sqlx::raw_sql("DROP TABLE IF EXISTS sqlite_stat1; DROP TABLE IF EXISTS sqlite_stat4;")
            .execute(&mut *conn)
            .await?;
    }
    Ok(present > 0)
}

/// Every table in Ferrofin's schema on PostgreSQL by name, quoted for a statement's
/// text. The first start refuses a schema that holds tables it did not create; one that
/// something else adds later is in the list.
async fn own_tables(conn: &mut sqlx::PgConnection) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables
         WHERE schemaname = current_schema() ORDER BY 1",
    )
    .fetch_all(conn)
    .await?)
}

/// How many prepared statements each pooled connection keeps when the
/// composition root does not say (`db_statement_cache`; owner decisions,
/// gl-1071 and gl-1243). sqlx's own default is 100, which evicted statements
/// still in use: every size of an `IN (…)` list was its own text. Each
/// connection keeps its own statements, so every slot costs memory on each
/// connection of the pool: before the lists were padded, 200 held 30 to 36 MiB
/// more than 100 on the bench library. With the lists padded
/// ([`crate::padded_in_list`]) a browse of that library runs 146 distinct read
/// statements instead of 465, and 150 holds them all, for 6 to 13 MiB more than
/// 100: a repeat browse prepares none on a connection, against 724 at 200
/// without the padding. That count was taken while a list was one statement
/// whatever its page size. The size is now part of the statement
/// (`sqlite_plans`), so each further size a list is asked for is one more.
pub const DEFAULT_STATEMENT_CACHE_CAPACITY: usize = 150;

/// The `auto` reader-pool size: **usable-core count** — the min of the CPU
/// affinity mask (`available_parallelism`) and the cgroup CFS quota.
///
/// The two disagree under container CPU *limits*: Docker `--cpus` and
/// Kubernetes CPU limits set a CFS quota but leave the affinity mask spanning
/// every host core, so `available_parallelism` alone over-sizes the pool.
/// Falls back to 4 when neither signal is readable.
///
/// ## Why pool ≈ cores is right in BOTH load regimes (measured, 2026-08-03)
///
/// SQLite reads on a page-cached library are CPU-bound, so the two candidate
/// regimes were measured with `suite/perf/pool-sweep.sh` (50-VU mixed lockstep
/// over all 83 read endpoints, 4-CPU container, sizes 4→64, order-reversed
/// control run to exclude cumulative-state confounds):
///
/// - **Saturation** (one hot endpoint, open-model): pool ≈ cores maximizes
///   throughput; beyond that adds scheduler overhead. (Phase-B, earlier.)
/// - **Mixed lockstep** (many endpoints, closed-model): pool = 4 gave median
///   p50 12.7 ms / 1087 rps total; pool = 64 collapsed to 141 rps with worst
///   endpoints 10-50× slower (items_series 266 ms → 14 s) — while the pool
///   sampler showed `in_use=50, idle=14`, i.e. **zero acquisition queueing**.
///   The wide pool loses to CPU oversubscription thrash: ~50 CPU-bound
///   queries time-slicing 4 cores finish ~uniformly late, where the
///   FIFO-at-cores queue finishes them in ~service time each. Processor
///   sharing only beats FIFO when job sizes vary wildly — which they did
///   before the 2026-08 aggregate-query fixes (per-name full-library scans of
///   seconds each convoyed the 4-slot queue into 19 s p50s). Fix the slow
///   queries, not the pool: with uniform-ish job sizes, pool = cores wins.
///
/// Re-derive with `suite/perf/pool-sweep.sh` before changing this; do not
/// resize from single-endpoint (or polluted-host) evidence. Raw curves:
/// `suite/perf/results/pool-sweep-c11f1ce.json`.
fn default_pool_size() -> u32 {
    usable_cores()
}

/// The number of CPUs this process may actually use — thread affinity capped by
/// the cgroup CFS quota, never below 1, defaulting to 4 when neither is legible.
///
/// This is Ferrofin's `Environment.ProcessorCount`: .NET reports the *container's*
/// core budget, not the host's, so anything ported from a C# expression over
/// `ProcessorCount` (the pool size here, `ServerConfiguration.CacheSize`) must
/// read the quota too — `std::thread::available_parallelism()` alone answers with
/// the host core count inside a `cpus: 4` container and silently diverges.
#[must_use]
pub fn usable_cores() -> u32 {
    let affinity = std::thread::available_parallelism()
        .ok()
        .and_then(|n| u32::try_from(n.get()).ok());
    match (affinity, cgroup_cpu_quota()) {
        (Some(a), Some(q)) => a.min(q).max(1),
        (Some(n), None) | (None, Some(n)) => n.max(1),
        (None, None) => 4,
    }
}

/// The whole-core CPU budget from the cgroup CFS quota, if one is set.
///
/// Reads cgroup v2 (`/sys/fs/cgroup/cpu.max`) when present, else falls back to
/// v1. Returns `None` when unlimited or unreadable (bare metal, quota `max`,
/// or non-Linux). The quota is rounded **up** — a 1.5-core limit permits 2.
fn cgroup_cpu_quota() -> Option<u32> {
    // cgroup v2: single `cpu.max` file present ⇒ trust it (`max` ⇒ unlimited).
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/cpu.max") {
        return quota_cores_from_cpu_max(&s);
    }
    // cgroup v1: quota and period live in separate files; -1 ⇒ unlimited.
    let q = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_quota_us").ok()?;
    let p = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_period_us").ok()?;
    quota_cores(q.trim().parse().ok()?, p.trim().parse().ok()?)
}

/// Parse a cgroup v2 `cpu.max` line (`"<quota|max> <period>"`) into whole cores.
fn quota_cores_from_cpu_max(s: &str) -> Option<u32> {
    let mut it = s.split_whitespace();
    let quota = it.next()?; // an integer, or the literal `max` (⇒ parse fails ⇒ None)
    let period = it.next()?.parse().ok()?;
    quota_cores(quota.parse().ok()?, period)
}

/// `ceil(quota / period)` as a core count, or `None` if either is non-positive.
fn quota_cores(quota: i64, period: i64) -> Option<u32> {
    if quota <= 0 || period <= 0 {
        return None;
    }
    u32::try_from((quota + period - 1) / period).ok() // ceil; i64 div_ceil is unstable
}

/// The `mmap_size` ceiling requested on every read connection.
///
/// This is a **maximum, not a reservation**: SQLite maps `min(mmap_size, file
/// size)` and extends the mapping as the database grows, so a generous ceiling
/// costs nothing on a small database and needs no adjustment as a library fills
/// up. Verified by growing a database from 0 to 183 MB with the pragma
/// untouched — resident memory tracked the file, not the ceiling, and reads
/// kept using the mapping. That is why this is a constant rather than a tunable
/// or something recomputed after a scan: there is no value to adapt.
///
/// SQLite clamps the request to its own compile-time `SQLITE_MAX_MMAP_SIZE`
/// (0x7FFF0000, just under 2 GiB), so asking for more is harmless and simply
/// resolves to that limit. A database larger than the clamp is still served
/// correctly — only the portion beyond it reads through the page cache.
///
/// Why it matters: without it, SQLite's page cache serves reads from the
/// process heap, and every connection contends on the shared page-cache mutex.
/// Measured on a 100-item list endpoint at 1500 req/s: 14,021 ms p50 with
/// 1,564 MB anonymous heap versus 2.9 ms p50 with 264 MB. See
/// `suite/micro/FINDINGS.md`.
const MMAP_SIZE_BYTES: i64 = 0x7FFF_0000;

/// One-time process-wide SQLite setup: drops the global allocator mutex and
/// registers Ferrofin's connection-local `RANDOM()` replacement.
///
/// SQLite's default build wraps every `sqlite3Malloc`/`sqlite3_free` in a global
/// mutex purely to keep `sqlite3_memory_used()` accurate. Nothing here reads
/// those counters, but every connection pays the mutex — and since each sqlx
/// SQLite connection is its own OS thread, the reader pool contends on ONE lock
/// for every allocation the query engine makes.
///
/// Profiling a 100-item list endpoint at 400 req/s found 82 of 85 mutex-blocked
/// stacks sitting in `sqlite3_free`/`sqlite3Malloc`. That contention is what
/// capped effective parallelism at ~1-2 on a 32-core box and produced the
/// capacity cliff where latency went from 5 ms to ~9 s between 200 and 400
/// req/s. It is also why a SMALLER reader pool measured faster: fewer threads,
/// less contention on the same global lock.
///
/// The second step registers [`sqlite_random`](crate::sqlite_random)'s
/// `ferrofin_random()` for every connection opened afterwards — the same story
/// one lock further on: SQLite's `RANDOM()` serializes every row of a random
/// sort on the global PRNG mutex.
///
/// It also turns the planner's reading of bound values off on every
/// connection, so a cached statement is never prepared again for a new
/// `LIMIT` (`sqlite_plans`).
///
/// On Linux it also registers the VFS that keeps a connection's mapping of the
/// database when another connection commits (`sqlite_mapping`).
///
/// Must run before the first connection is opened — `sqlite3_config` fails once
/// SQLite has initialized, which is why this is a process-wide one-shot on the
/// connect path rather than per-pool setup. Every path in this crate that opens
/// SQLite calls it first, and the server calls it before anything else at boot;
/// any new raw open (a `SqliteConnectOptions` connect) must call it first too.
/// A failure is not fatal: SQLite was already initialized and keeps its default
/// allocator bookkeeping, which is logged as a warning because it brings the
/// capacity cliff back.
///
/// Returns whether `MEMSTATUS` was turned off (the answer of the first call).
pub fn init_sqlite() -> bool {
    static MEMSTATUS_OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MEMSTATUS_OFF.get_or_init(|| {
        // SAFETY: `sqlite3_config` is only unsafe because it must not race with
        // an initialized library or a live connection. The `OnceLock` serializes
        // callers of this function; ordering against other SQLite use rests on
        // every opener calling it first, and `serve_once` calling it before any
        // other boot work.
        let rc = unsafe {
            libsqlite3_sys::sqlite3_config(libsqlite3_sys::SQLITE_CONFIG_MEMSTATUS, 0_i32)
        };
        if rc != libsqlite3_sys::SQLITE_OK {
            tracing::warn!(
                rc,
                "sqlite3_config(MEMSTATUS, 0) declined — SQLite was already \
                 initialized; keeping default allocator bookkeeping"
            );
        }
        // Strictly after the `sqlite3_config` above: registering an
        // auto-extension initializes SQLite, and `sqlite3_config` is refused
        // once that has happened.
        crate::sqlite_random::register_random_function();
        crate::sqlite_now::register();
        crate::sqlite_casing::register();
        crate::sqlite_plans::register();
        #[cfg(target_os = "linux")]
        crate::sqlite_mapping::register();
        rc == libsqlite3_sys::SQLITE_OK
    })
}

#[cfg(test)]
pub(crate) mod tests {

    /// A caller dropped while it acquires the in-memory pool's one connection,
    /// as a cancelled task's is, does not cost the pool that connection
    /// (gl-2291).
    #[tokio::test]
    async fn an_in_memory_database_survives_a_dropped_acquire() {
        let db = Database::connect_in_memory().await.expect("memory");
        db.run_migrations().await.expect("migrate");
        let pool = db.sqlite_pool().expect("SQLite");
        // A connection goes back to its pool in a task of its own.
        while pool.num_idle() == 0 {
            tokio::task::yield_now().await;
        }
        drop(futures_util::FutureExt::now_or_never(pool.acquire()));
        assert_eq!(pool.size(), 1, "the pool still has its connection");
        sqlx::query(r#"SELECT "Id" FROM "BaseItems""#)
            .fetch_all(pool)
            .await
            .expect("the tables are still there");
        // The ping can answer before the caller is dropped, and the age limits take minutes.
        assert!(!pool.options().get_test_before_acquire());
        assert_eq!(pool.options().get_idle_timeout(), None);
        assert_eq!(pool.options().get_max_lifetime(), None);
    }

    /// A start's record is written, replaced by a later build's, and removed
    /// by a start whose conversions did not all succeed (gl-1952); removing
    /// it again is a no-op.
    #[tokio::test]
    async fn a_start_record_is_written_and_cleared() {
        let db = Database::connect_in_memory().await.expect("memory");
        db.run_migrations().await.expect("migrate");
        db.record_started("v1").await.expect("record");
        db.record_started("v2").await.expect("record again");
        assert_eq!(
            db.meta_get(STARTED_KEY).await.expect("read").as_deref(),
            Some("v2")
        );
        db.clear_started().await.expect("clear");
        db.clear_started().await.expect("clear again");
        assert_eq!(db.meta_get(STARTED_KEY).await.expect("read"), None);
    }

    /// The gate on the post-migration `foreign_key_check`.
    ///
    /// The check is skipped on a boot whose `MIGRATOR.run` applied nothing —
    /// that boot changed no schema, so it can have introduced no violation, and
    /// the boot that DID apply the migration already checked. The whole
    /// argument rests on this counter telling "applied something" from "history
    /// check only", so it is pinned here: `0` before any migration exists (the
    /// table itself is absent — this must not error), the full chain length
    /// after, and unchanged across a re-open. If it ever reported a constant,
    /// the check would silently stop running on the boots that need it.
    /// A boot repair's snapshot is written once, beside the file, and never
    /// over an earlier one; an in-memory database has none.
    #[tokio::test]
    async fn a_repair_snapshot_is_taken_once_beside_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let db = Database::connect(&format!("sqlite://{}", path.display()))
            .await
            .expect("connect");
        db.run_migrations().await.expect("migrate");
        let written = db.snapshot_once("db.pre-rehome").await.expect("snapshot");
        assert_eq!(written, Some(dir.path().join("jellyfin.db.pre-rehome")));
        assert!(dir.path().join("jellyfin.db.pre-rehome").is_file());
        assert_eq!(
            db.snapshot_once("db.pre-rehome").await.expect("again"),
            None
        );
        let memory = Database::connect_in_memory().await.expect("memory");
        assert_eq!(
            memory.snapshot_once("db.pre-rehome").await.expect("memory"),
            None
        );
    }

    /// Temporary storage stays on disk: the bundled SQLite's compile-time
    /// default, which no connection overrides, so the Optimize Database task's
    /// vacuum writes its copy of the database to a file, as Jellyfin's does
    /// under its `temp_store=1`.
    #[tokio::test]
    async fn temp_store_stays_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let db = Database::connect(&format!("sqlite://{}", path.display()))
            .await
            .expect("connect");
        for (name, pool) in [("writer", db.writer()), ("readers", db.pool())] {
            let (on_disk, temp_store): (bool, i64) = sql::query_as(
                "SELECT sqlite_compileoption_used('TEMP_STORE=1'), temp_store FROM pragma_temp_store",
            )
            .fetch_one(pool)
            .await
            .expect("compile options");
            assert!(on_disk, "built with SQLITE_TEMP_STORE=1");
            assert_eq!(temp_store, 0, "the {name} pool overrides the default");
        }
    }

    /// An existing repair snapshot is kept as an earlier boot left it, and
    /// something other than a file on its name fails the repair instead of
    /// letting it run with no snapshot.
    #[tokio::test]
    async fn a_repair_snapshot_keeps_an_earlier_one_and_refuses_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let db = Database::connect(&format!("sqlite://{}", path.display()))
            .await
            .expect("connect");
        db.run_migrations().await.expect("migrate");
        let earlier = dir.path().join("jellyfin.db.pre-rehome");
        std::fs::write(&earlier, b"an earlier boot's snapshot").expect("earlier");
        assert_eq!(db.snapshot_once("db.pre-rehome").await.expect("kept"), None);
        assert!(
            std::fs::read(&earlier).expect("read") == b"an earlier boot's snapshot",
            "an earlier boot's snapshot is left as it was"
        );

        std::fs::create_dir(dir.path().join("jellyfin.db.pre-harmonize")).expect("squat");
        let err = db
            .snapshot_once("db.pre-harmonize")
            .await
            .expect_err("a directory is no snapshot");
        assert!(
            matches!(&err, crate::DbError::Backup { path, .. } if path.ends_with("jellyfin.db.pre-harmonize")),
            "unexpected error: {err}"
        );
        assert!(
            !dir.path()
                .join("jellyfin.db.pre-harmonize.partial")
                .exists()
        );
    }

    /// A kill during a repair snapshot leaves a truncated file, but only under
    /// its temporary name: the final name is given to complete snapshots only,
    /// so the next attempt is not fooled, removes the leftover and starts over.
    #[tokio::test]
    async fn an_interrupted_repair_snapshot_is_redone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let db = Database::connect(&format!("sqlite://{}", path.display()))
            .await
            .expect("connect");
        db.run_migrations().await.expect("migrate");
        let partial = dir.path().join("jellyfin.db.pre-rehome.partial");
        std::fs::write(&partial, b"SQLite format 3\0cut short").expect("leftover");

        let written = db.snapshot_once("db.pre-rehome").await.expect("snapshot");
        assert_eq!(written, Some(dir.path().join("jellyfin.db.pre-rehome")));
        assert!(!partial.exists(), "the interrupted attempt is removed");
        assert_eq!(
            newest_migration(&dir.path().join("jellyfin.db.pre-rehome")).await,
            MIGRATOR.iter().last().map(|m| m.version),
            "the snapshot is a complete copy of the database"
        );
    }

    /// The newest migration the database file at `path` records, read-only:
    /// a file that opens and answers this is a complete database.
    async fn newest_migration(path: &std::path::Path) -> Option<i64> {
        use sqlx::ConnectOptions as _;
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .connect()
            .await
            .expect("open the snapshot");
        let ok: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&mut conn)
            .await
            .expect("integrity_check");
        assert_eq!(ok, "ok", "{} is not intact", path.display());
        let newest = sqlx::query_scalar(r#"SELECT MAX(version) FROM "_sqlx_migrations""#)
            .fetch_one(&mut conn)
            .await
            .expect("newest migration");
        sqlx::Connection::close(conn).await.expect("close");
        newest
    }

    /// A copy taken while another process holds a read transaction misses no
    /// commit. The checkpoint cannot fold the write-ahead log into the file
    /// then (it reports itself busy rather than failing), so a file copy would
    /// lack the commit made after that reader began; the copy is a
    /// `VACUUM INTO` instead.
    #[tokio::test]
    async fn a_copy_taken_while_another_process_reads_has_every_commit() {
        use sqlx::ConnectOptions as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        // No busy timeout: the checkpoint gives up at once instead of after 30 s.
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::ZERO);
        let mut conn = options.clone().connect().await.expect("connect");
        sqlx::raw_sql("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
            .execute(&mut conn)
            .await
            .expect("seed");
        let mut reader = options.connect().await.expect("reader");
        sqlx::raw_sql("BEGIN; SELECT COUNT(*) FROM t;")
            .execute(&mut reader)
            .await
            .expect("read transaction");
        sqlx::query("INSERT INTO t VALUES (2)")
            .execute(&mut conn)
            .await
            .expect("a commit the reader's view predates");
        let (_, log, checkpointed): (i64, i64, i64) =
            sqlx::query_as("PRAGMA wal_checkpoint(PASSIVE)")
                .fetch_one(&mut conn)
                .await
                .expect("checkpoint");
        assert!(log > checkpointed, "the reader keeps a commit in the WAL");

        let backup = dir.path().join("jellyfin.db.pre-0007");
        copy_database_file(&mut conn, &path, &backup)
            .await
            .expect("copy");
        sqlx::raw_sql("COMMIT;")
            .execute(&mut reader)
            .await
            .expect("end the read");

        let mut copy = SqliteConnectOptions::new()
            .filename(&backup)
            .read_only(true)
            .connect()
            .await
            .expect("open the copy");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(&mut copy)
            .await
            .expect("count");
        assert_eq!(rows, 2, "the copy must hold the commit still in the WAL");
        assert!(!dir.path().join("jellyfin.db.pre-0007.partial").exists());
    }

    /// Another process that commits while the file is being copied can
    /// checkpoint into it (its automatic checkpoint runs every 1000 pages):
    /// the copy then holds the first half of the file from before that
    /// checkpoint and the second half from after it. Nothing reports that, so
    /// the log is looked at once the copy is done, and a copy it cannot vouch
    /// for is taken again with `VACUUM INTO`.
    #[tokio::test]
    async fn a_copy_another_process_wrote_through_is_taken_again() {
        use sqlx::ConnectOptions as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal);
        let mut conn = options.clone().connect().await.expect("connect");
        sqlx::raw_sql(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
             CREATE INDEX t_v ON t (v);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
             INSERT INTO t SELECT i, printf('%0100d', i) FROM n;",
        )
        .execute(&mut conn)
        .await
        .expect("seed");
        let mut other = options.connect().await.expect("the other process");

        let backup = dir.path().join("jellyfin.db.pre-0044");
        copy_database_file_with(&mut conn, &path, &backup, async |from, to| {
            let before = std::fs::read(from)?;
            sqlx::raw_sql(
                "UPDATE t SET v = printf('%0100d', 9999 - id);
                 PRAGMA wal_checkpoint(PASSIVE);",
            )
            .execute(&mut other)
            .await
            .expect("a commit and a checkpoint during the copy");
            let after = std::fs::read(from)?;
            let middle = before.len() / 2;
            std::fs::write(to, [&before[..middle], &after[middle..]].concat())
        })
        .await
        .expect("copy");

        let mut copy = SqliteConnectOptions::new()
            .filename(&backup)
            .read_only(true)
            .connect()
            .await
            .expect("open the copy");
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check(1)")
            .fetch_one(&mut copy)
            .await
            .expect("integrity check");
        assert_eq!(integrity, "ok", "the copy must not be torn");
        let first: String = sqlx::query_scalar("SELECT v FROM t WHERE id = 1")
            .fetch_one(&mut copy)
            .await
            .expect("read the copy");
        assert_eq!(
            first,
            format!("{:0100}", 9998),
            "the copy is taken again, so it holds the commit made during the first one"
        );
    }

    /// With nothing else on the database the copy is the file itself, not a
    /// `VACUUM INTO` of it: a rewritten copy is not the file the operator had.
    #[tokio::test]
    async fn a_copy_nothing_wrote_through_is_the_file_itself() {
        use sqlx::ConnectOptions as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let mut conn = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .connect()
            .await
            .expect("connect");
        sqlx::raw_sql("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
            .execute(&mut conn)
            .await
            .expect("seed");

        let backup = dir.path().join("jellyfin.db.pre-0044");
        copy_database_file_with(&mut conn, &path, &backup, async |_, to| {
            std::fs::write(to, "what the file copy wrote")
        })
        .await
        .expect("copy");

        assert_eq!(
            std::fs::read_to_string(&backup).expect("read the copy"),
            "what the file copy wrote"
        );
    }

    /// Seeds a database file with every migration up to `last` applied and
    /// recorded, with foreign keys off as on the real migration connection,
    /// and returns its `sqlite://` url.
    async fn seed_database_through(path: &std::path::Path, last: i64) -> String {
        use sqlx::ConnectOptions as _;
        use sqlx::migrate::Migrate as _;
        init_sqlite(); // the chain calls Ferrofin's SQL functions (0031: `ferrofin_clean_value`)
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(false)
            .connect()
            .await
            .expect("open seed db");
        conn.ensure_migrations_table(&MIGRATOR.table_name)
            .await
            .expect("migrations table");
        for m in MIGRATOR.iter().filter(|m| m.version <= last) {
            sqlx::raw_sql(m.sql.clone())
                .execute(&mut conn)
                .await
                .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
            sqlx::query(
                "INSERT INTO _sqlx_migrations \
                 (version, description, installed_on, success, checksum, execution_time) \
                 VALUES (?1, ?2, CURRENT_TIMESTAMP, TRUE, ?3, 0)",
            )
            .bind(m.version)
            .bind(&*m.description)
            .bind(&*m.checksum)
            .execute(&mut conn)
            .await
            .expect("record migration");
        }
        sqlx::Connection::close(conn).await.expect("close");
        format!("sqlite://{}", path.display())
    }

    /// The newest migration and the one before it: an upgrade from the second
    /// to the first has no table rebuild to run.
    fn last_two_migrations() -> (i64, i64) {
        let versions: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
        let [.., previous, head] = versions[..] else {
            panic!("the chain has two migrations");
        };
        assert!(
            REBUILD_MIGRATIONS
                .iter()
                .all(|&rebuild| rebuild <= previous),
            "the newest migration is a table rebuild, so no upgrade through the real chain \
             takes the snapshot these tests check: they need another way in"
        );
        (previous, head)
    }

    /// Jellyfin snapshots its database before any pending migration, not only
    /// before a table rebuild, so a boot whose migrations end in a refused open
    /// always leaves a copy to restore: here an upgrade that runs only the
    /// newest migration, then fails the foreign-key check.
    #[tokio::test]
    async fn a_failed_upgrade_keeps_a_snapshot_even_without_a_rebuild() {
        use sqlx::ConnectOptions as _;
        let (previous, head) = last_two_migrations();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_database_through(&path, previous).await;
        let mut conn = SqliteConnectOptions::from_str(&url)
            .expect("options")
            .foreign_keys(false)
            .connect()
            .await
            .expect("connect with enforcement off");
        sqlx::query(
            r#"INSERT INTO "BaseItemProviders" ("ItemId","ProviderId","ProviderValue")
               VALUES ('ffffffff-ffff-ffff-ffff-ffffffffffff','Tmdb','1')"#,
        )
        .execute(&mut conn)
        .await
        .expect("plant a provider id whose item does not exist");
        sqlx::Connection::close(conn).await.expect("close");

        let err = Database::connect_sized(&url, Some(1))
            .await
            .expect_err("a foreign-key violation must refuse the open");
        assert!(
            matches!(err, crate::DbError::MigrationIntegrity { .. }),
            "unexpected error: {err}"
        );
        let snapshot = path.with_extension(format!("db.pre-{head:04}"));
        assert_eq!(
            newest_migration(&snapshot).await,
            Some(previous),
            "the snapshot is the database as it was before the upgrade"
        );
    }

    /// Before an ordinary migration the copy is complete, named after the first
    /// pending migration, and handed back for the caller to delete.
    #[tokio::test]
    async fn an_ordinary_migration_gets_a_snapshot_for_the_boot_to_delete() {
        use sqlx::ConnectOptions as _;
        let (previous, head) = last_two_migrations();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_database_through(&path, previous).await;
        let mut conn = SqliteConnectOptions::from_str(&url)
            .expect("options")
            .journal_mode(SqliteJournalMode::Wal)
            .connect()
            .await
            .expect("connect");

        let snapshot = backup_before_migrations(&mut conn, &path)
            .await
            .expect("snapshot");
        sqlx::Connection::close(conn).await.expect("close");
        let expected = path.with_extension(format!("db.pre-{head:04}"));
        assert_eq!(snapshot.as_deref(), Some(expected.as_path()));
        assert_eq!(
            newest_migration(&expected).await,
            Some(previous),
            "the snapshot is the database before the pending migration"
        );
    }

    /// Like Jellyfin's, the snapshot before an ordinary migration is deleted
    /// once the boot has passed, so upgrades do not pile copies up. (That one
    /// is taken at all is
    /// `an_ordinary_migration_gets_a_snapshot_for_the_boot_to_delete`'s and
    /// `a_failed_upgrade_keeps_a_snapshot_even_without_a_rebuild`'s to show.)
    #[tokio::test]
    async fn an_upgrade_that_passes_deletes_its_snapshot() {
        let (previous, head) = last_two_migrations();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_database_through(&path, previous).await;

        let db = Database::connect_sized(&url, Some(1))
            .await
            .expect("upgrade");
        let at: i64 = sql::query_scalar(r#"SELECT MAX(version) FROM "_sqlx_migrations""#)
            .fetch_one(db.pool())
            .await
            .expect("version");
        assert_eq!(at, head, "migrated to head");
        let snapshot = path.with_extension(format!("db.pre-{head:04}"));
        assert!(!snapshot.exists(), "the snapshot is deleted after the boot");
        assert!(
            !path
                .with_extension(format!("db.pre-{head:04}.partial"))
                .exists()
        );
    }

    /// The snapshot before an ordinary migration is an extra: one that cannot
    /// be written (a full disk; here a directory squatting on its name) warns
    /// and lets the upgrade go on, unlike the one kept before a table rebuild
    /// (owner decision, 2026-10-25).
    #[tokio::test]
    async fn an_unwritable_snapshot_before_an_ordinary_migration_does_not_stop_the_upgrade() {
        let (previous, head) = last_two_migrations();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_database_through(&path, previous).await;
        let squatter = path.with_extension(format!("db.pre-{head:04}"));
        std::fs::create_dir(&squatter).expect("squat on the snapshot");

        let db = Database::connect_sized(&url, Some(1))
            .await
            .expect("the upgrade goes on without the snapshot");
        let at: i64 = sql::query_scalar(r#"SELECT MAX(version) FROM "_sqlx_migrations""#)
            .fetch_one(db.pool())
            .await
            .expect("version");
        assert_eq!(at, head, "migrated to head");
        assert!(squatter.is_dir(), "the squatting directory is left alone");
        assert!(
            !path
                .with_extension(format!("db.pre-{head:04}.partial"))
                .exists(),
            "the half-written copy does not keep holding the disk"
        );
    }

    #[tokio::test]
    async fn a_missing_database_is_reported_and_not_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        assert_eq!(
            super::inspect_migration_history(&path)
                .await
                .expect("inspect"),
            super::MigrationHistory::Missing
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("list").count(),
            0,
            "inspecting must not create the database"
        );
    }

    #[tokio::test]
    async fn an_empty_file_has_no_migration_history_and_stays_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        std::fs::write(&path, []).expect("empty file");
        assert_eq!(
            super::inspect_migration_history(&path)
                .await
                .expect("inspect"),
            super::MigrationHistory::NoHistory
        );
        assert_eq!(std::fs::metadata(&path).expect("metadata").len(), 0);
    }

    #[rstest::rstest]
    #[case::unrelated_tables("CREATE TABLE Users (Id TEXT);", super::MigrationHistory::NoHistory)]
    #[case::empty_ef_history(
        r#"CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT, "ProductVersion" TEXT);"#,
        super::MigrationHistory::Empty
    )]
    #[case::empty_sqlx_history(
        "CREATE TABLE _sqlx_migrations (version BIGINT);",
        super::MigrationHistory::Empty
    )]
    #[case::recorded_ef_history(
        r#"CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT, "ProductVersion" TEXT);
           INSERT INTO "__EFMigrationsHistory" VALUES ('20250000000000_Initial', '9.0.0');"#,
        super::MigrationHistory::Recorded
    )]
    #[case::empty_sqlx_beside_recorded_ef(
        r#"CREATE TABLE _sqlx_migrations (version BIGINT);
           CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT, "ProductVersion" TEXT);
           INSERT INTO "__EFMigrationsHistory" VALUES ('20250000000000_Initial', '9.0.0');"#,
        super::MigrationHistory::Recorded
    )]
    #[tokio::test]
    async fn migration_history_is_read_from_either_table(
        #[case] sql: &'static str,
        #[case] expected: super::MigrationHistory,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        crate::test_support::create_sqlite_file(&path, sql).await;
        assert_eq!(
            super::inspect_migration_history(&path)
                .await
                .expect("inspect"),
            expected
        );
    }

    #[tokio::test]
    async fn a_migrated_database_has_recorded_history() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let db = Database::connect(&format!("sqlite://{}", path.display()))
            .await
            .expect("connect");
        db.run_migrations().await.expect("migrate");
        db.close().await;
        assert_eq!(
            super::inspect_migration_history(&path)
                .await
                .expect("inspect"),
            super::MigrationHistory::Recorded
        );
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_database_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        std::fs::write(&path, b"this is not a sqlite database file at all").expect("write");
        assert!(super::inspect_migration_history(&path).await.is_err());
    }

    #[tokio::test]
    async fn applied_migration_count_tracks_the_chain_and_is_stable_on_reopen() {
        use sqlx::ConnectOptions as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("count.db");
        let url = format!("sqlite://{}", path.display());

        let mut fresh = SqliteConnectOptions::from_str(&url)
            .expect("options")
            .create_if_missing(true)
            .connect()
            .await
            .expect("connect");
        assert_eq!(
            super::applied_migration_count(&mut fresh)
                .await
                .expect("count on a database with no history table"),
            0,
            "a database with no _sqlx_migrations must count 0, not error"
        );
        sqlx::Connection::close(fresh).await.expect("close");

        let db = Database::connect(&url).await.expect("connect");
        drop(db);

        let mut migrated = SqliteConnectOptions::from_str(&url)
            .expect("options")
            .connect()
            .await
            .expect("reconnect");
        let after = super::applied_migration_count(&mut migrated)
            .await
            .expect("count after migrating");
        let expected = i64::try_from(MIGRATOR.iter().count()).expect("chain length fits i64");
        assert_eq!(
            after, expected,
            "every bundled migration must be recorded — this is what makes \
             'nothing was applied' distinguishable from 'the chain just ran'"
        );

        // The second open is the no-op path the skip exists for: the count must
        // come back identical, so `before == after` and the scan is skipped.
        let db = Database::connect(&url).await.expect("reconnect handle");
        drop(db);
        assert_eq!(
            super::applied_migration_count(&mut migrated)
                .await
                .expect("count after a no-op open"),
            after,
            "a no-op open must leave the count untouched"
        );
        sqlx::Connection::close(migrated).await.expect("close");
    }

    /// Every connection gets the SQLite tuning: the log's limit counts on the
    /// one whose commit starts the log over, which any of them can be, and each
    /// waits for a lock on its own.
    #[tokio::test]
    async fn every_pool_gets_the_sqlite_tuning() {
        let small = SqliteTuning {
            journal_size_limit_mib: 16,
            busy_timeout_secs: 5,
        };
        for (tuning, limit, wait) in [
            (SqliteTuning::default(), 134_217_728, 30_000),
            (small, 16_777_216, 5_000),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let url = format!("sqlite://{}", dir.path().join("tuned.db").display());
            let db = Database::connect_tuned(&url, Some(1), None, tuning)
                .await
                .expect("connect");
            let parts = db.backend.sqlite().expect("SQLite");
            for (name, pool) in [
                ("reader", db.sqlite_pool().expect("SQLite")),
                ("writer", db.sqlite_writer().expect("SQLite")),
                ("snapshots", &parts.snapshotter),
                ("checkpoints", &parts.checkpointer),
            ] {
                let in_force: i64 = sqlx::query_scalar("PRAGMA journal_size_limit")
                    .fetch_one(pool)
                    .await
                    .expect("read journal_size_limit");
                assert_eq!(in_force, limit, "{name}: {tuning:?}");
                let in_force: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
                    .fetch_one(pool)
                    .await
                    .expect("read busy_timeout");
                assert_eq!(in_force, wait, "{name}: {tuning:?}");
            }
        }
    }

    /// The `mmap_size` ceiling must survive database growth without being
    /// re-applied, because nothing re-applies it: it is set once when a pooled
    /// connection opens, and a fresh install whose library is imported later
    /// would otherwise be stuck with whatever was right at first boot.
    ///
    /// Asserts the two properties that make the fixed ceiling correct: SQLite
    /// clamps the request to its own maximum rather than rejecting it, and the
    /// effective value is unchanged after the file grows by orders of magnitude.
    #[tokio::test]
    async fn mmap_ceiling_is_clamped_and_survives_database_growth() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("grow.db");
        let url = format!("sqlite://{}", path.display());
        let db = Database::connect(&url).await.expect("connect");

        let effective: i64 = sql::query_scalar("PRAGMA mmap_size")
            .fetch_one(db.pool())
            .await
            .expect("read mmap_size");
        assert!(
            effective > 0,
            "mmap must be enabled — with it off, list endpoints collapse under load"
        );
        assert!(
            effective <= MMAP_SIZE_BYTES,
            "SQLite clamps to its own maximum; asking for more must not error"
        );

        sql::query("CREATE TABLE grow (id INTEGER PRIMARY KEY, blob TEXT)")
            .execute(db.writer())
            .await
            .expect("create");
        let payload = "x".repeat(2048);
        for _ in 0..2000 {
            sql::query("INSERT INTO grow (blob) VALUES (?1)")
                .bind(&payload)
                .execute(db.writer())
                .await
                .expect("insert");
        }

        // The pragma was never re-applied, and the reads below must still work
        // against the now much larger file.
        let after: i64 = sql::query_scalar("PRAGMA mmap_size")
            .fetch_one(db.pool())
            .await
            .expect("read mmap_size after growth");
        assert_eq!(
            after, effective,
            "the ceiling must not need re-applying as the database grows"
        );
        let rows: i64 = sql::query_scalar("SELECT COUNT(*) FROM grow")
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(rows, 2000);
    }

    use super::*;

    /// The 31 head tables the migration must create.
    const EXPECTED_TABLES: &[&str] = &[
        "AccessSchedules",
        "ActivityLogs",
        "AncestorIds",
        "ApiKeys",
        "AttachmentStreamInfos",
        "BaseItemImageInfos",
        "BaseItemMetadataFields",
        "BaseItemProviders",
        "BaseItemTrailerTypes",
        "BaseItems",
        "Chapters",
        "CustomItemDisplayPreferences",
        "DeviceOptions",
        "Devices",
        "DisplayPreferences",
        "HomeSection",
        "ImageInfos",
        "ItemDisplayPreferences",
        "ItemValues",
        "ItemValuesMap",
        "KeyframeData",
        "LinkedChildren",
        "MediaSegments",
        "MediaStreamInfos",
        "PeopleBaseItemMap",
        "Peoples",
        "Permissions",
        "Preferences",
        "TrickplayInfos",
        "UserData",
        "Users",
    ];

    /// Seeds a file database at the pre-0007 schema (migrations 0001–0006
    /// applied and recorded) so a test can drive the real 0007+ upgrade path
    /// over pre-existing rows. Returns the `sqlite://` url.
    #[allow(clippy::too_many_lines)] // linear seed of many representative rows
    pub(crate) async fn seed_pre_0007_database(path: &std::path::Path) -> String {
        use sqlx::ConnectOptions;
        // Foreign keys ON here so the seeded child rows are genuinely
        // constrained — exactly the production shape that made the 0007
        // rebuild cascade-delete them.
        use sqlx::migrate::Migrate;
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .connect()
            .await
            .expect("open seed db");
        conn.ensure_migrations_table(&MIGRATOR.table_name)
            .await
            .expect("migrations table");
        for m in MIGRATOR.iter().filter(|m| m.version <= 6) {
            sqlx::raw_sql(m.sql.clone())
                .execute(&mut conn)
                .await
                .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
            sqlx::query(
                "INSERT INTO _sqlx_migrations \
                 (version, description, installed_on, success, checksum, execution_time) \
                 VALUES (?1, ?2, CURRENT_TIMESTAMP, TRUE, ?3, 0)",
            )
            .bind(m.version)
            .bind(&*m.description)
            .bind(&*m.checksum)
            .execute(&mut conn)
            .await
            .expect("record migration");
        }
        // A user with an IsAdministrator permission (Kind=2) + a preference +
        // a played UserData row — the FK children that must survive the
        // Users/BaseItems rebuilds in 0007.
        let uid = "eef5ffe4-b970-4ed2-8ce8-f1881e032051";
        sqlx::query(
            r#"INSERT INTO "Users" ("Id","AuthenticationProviderId","DisplayCollectionsView",
               "DisplayMissingEpisodes","EnableAutoLogin","EnableLocalPassword",
               "EnableNextEpisodeAutoPlay","EnableUserPreferenceAccess","HidePlayedInLatest",
               "InternalId","InvalidLoginAttemptCount","MaxActiveSessions","MustUpdatePassword",
               "NormalizedUsername","PasswordResetProviderId","PlayDefaultAudioTrack",
               "RememberAudioSelections","RememberSubtitleSelections","RowVersion","SubtitleMode",
               "SyncPlayAccess","Username")
               VALUES (?1,'auth',0,0,0,0,1,1,1,1,0,0,0,'ADMIN','reset',1,1,1,0,0,0,'admin')"#,
        )
        .bind(uid)
        .execute(&mut conn)
        .await
        .expect("seed user");
        sqlx::query(
            r#"INSERT INTO "Permissions" ("Id","Kind","RowVersion","Value","UserId")
               VALUES (1,2,0,1,?1)"#,
        )
        .bind(uid)
        .execute(&mut conn)
        .await
        .expect("seed permission");
        sqlx::query(
            r#"INSERT INTO "Preferences" ("Id","Kind","RowVersion","Value","UserId")
               VALUES (1,0,0,'x',?1)"#,
        )
        .bind(uid)
        .execute(&mut conn)
        .await
        .expect("seed preference");
        // A BaseItem + a UserData child (watch history) referencing it.
        let item = "00000000-0000-0000-0000-0000000000aa";
        sqlx::query(
            r#"INSERT INTO "BaseItems" ("Id","IsFolder","IsInMixedFolder","IsLocked","IsMovie",
               "IsRepeat","IsSeries","IsVirtualItem","Type")
               VALUES (?1,0,0,0,1,0,0,0,'MediaBrowser.Controller.Entities.Movies.Movie')"#,
        )
        .bind(item)
        .execute(&mut conn)
        .await
        .expect("seed item");
        sqlx::query(
            r#"INSERT INTO "UserData" ("ItemId","UserId","CustomDataKey","IsFavorite",
               "PlayCount","PlaybackPositionTicks","Played")
               VALUES (?1,?2,?1,0,1,0,1)"#,
        )
        .bind(item)
        .bind(uid)
        .execute(&mut conn)
        .await
        .expect("seed userdata");
        // A second item as the primary version, linked from `item` via a
        // LOWERCASE PrimaryVersionId — the alternate-version link that the
        // migration must uppercase (read case-sensitively).
        let primary = "00000000-0000-0000-0000-0000000000bb";
        sqlx::query(
            r#"INSERT INTO "BaseItems" ("Id","IsFolder","IsInMixedFolder","IsLocked","IsMovie",
               "IsRepeat","IsSeries","IsVirtualItem","Type")
               VALUES (?1,0,0,0,1,0,0,0,'MediaBrowser.Controller.Entities.Movies.Movie')"#,
        )
        .bind(primary)
        .execute(&mut conn)
        .await
        .expect("seed primary item");
        sqlx::query(r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?1 WHERE "Id" = ?2"#)
            .bind(primary)
            .bind(item)
            .execute(&mut conn)
            .await
            .expect("link alternate version");
        // A Live TV tuner + channel + programme with LOWERCASE GUIDs — the
        // join key (`Channels.Id = Programs.ChannelId`) and by-id lookups the
        // migration must uppercase or Live TV goes blank after upgrade.
        let tuner = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let channel = "11111111-2222-3333-4444-555555555555";
        sqlx::query(
            r#"INSERT INTO "LiveTvTunerHosts" ("Id","Url","Type","Data")
               VALUES (?1,'http://x','m3u','{}')"#,
        )
        .bind(tuner)
        .execute(&mut conn)
        .await
        .expect("seed tuner");
        sqlx::query(
            r#"INSERT INTO "LiveTvChannels" ("Id","TunerHostId","Name","StreamUrl")
               VALUES (?1,?2,'Ch','http://s')"#,
        )
        .bind(channel)
        .bind(tuner)
        .execute(&mut conn)
        .await
        .expect("seed channel");
        sqlx::query(
            r#"INSERT INTO "LiveTvPrograms" ("Id","ChannelId","StartDate","Title")
               VALUES ('66666666-7777-8888-9999-aaaaaaaaaaaa',?1,'2026-01-01 00:00:00','Show')"#,
        )
        .bind(channel)
        .execute(&mut conn)
        .await
        .expect("seed programme");
        sqlx::Connection::close(conn).await.expect("close");
        format!("sqlite://{}", path.display())
    }

    /// Regression for the 0007 cascade-delete data-loss bug: rebuilding a
    /// parent table (`Users`/`BaseItems`) via DROP fired `ON DELETE CASCADE`
    /// on every FK child, wiping Permissions/Preferences/Devices/UserData on
    /// any populated database. The migration connection must run with foreign
    /// keys OFF so the rebuild preserves child rows.
    #[tokio::test]
    async fn upgrading_a_populated_database_preserves_fk_child_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_pre_0007_database(&path).await;

        // The real upgrade path: connect_sized runs 0007..=head with the fix.
        let db = Database::connect_sized(&url, Some(1))
            .await
            .expect("upgrade a populated database");

        let head = MIGRATOR.iter().last().map_or(0, |m| m.version);
        let at: i64 = sql::query_scalar(r#"SELECT MAX(version) FROM "_sqlx_migrations""#)
            .fetch_one(db.pool())
            .await
            .expect("version");
        assert_eq!(at, head, "migrated to head");

        for (table, expected) in [
            ("Permissions", 1),
            ("Preferences", 1),
            ("Users", 1),
            ("BaseItems", 3), // seeded movie + its primary version + placeholder
            ("UserData", 1),
        ] {
            let n: i64 = sql::query_scalar(sql::AssertSqlSafe(format!(
                r#"SELECT COUNT(*) FROM "{table}""#
            )))
            .fetch_one(db.pool())
            .await
            .unwrap_or_else(|e| panic!("count {table}: {e}"));
            assert_eq!(n, expected, "`{table}` rows must survive the 0007 rebuild");
        }
        // The admin's IsAdministrator permission specifically — this is what
        // the device-access check needs, and losing it broke login.
        let admin: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "Permissions" WHERE "Kind" = 2 AND "Value" = 1"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("admin perm");
        assert_eq!(admin, 1, "the IsAdministrator permission must survive");
    }

    /// Invariant guard for the GUID-casing bug class: after upgrading a
    /// populated database, NO column may still hold a lowercase hyphenated
    /// GUID. The seed plants lowercase GUIDs in the columns the migration is
    /// responsible for (user/item ids, `PrimaryVersionId`, Live TV
    /// channel/programme ids); this test scans EVERY TEXT column of EVERY
    /// table so a future column added without a matching UPPER also trips it.
    ///
    /// N-format keys (`PresentationUniqueKey`, `CustomDataKey`,
    /// `ActivityLogs.ItemId`) are lowercase BY DESIGN but carry no hyphens, so
    /// the hyphenated-GUID pattern never matches them.
    #[tokio::test]
    async fn upgrading_a_populated_database_leaves_no_lowercase_guid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_pre_0007_database(&path).await;
        let db = Database::connect_sized(&url, Some(1))
            .await
            .expect("upgrade");

        // A lowercase hyphenated GUID: 8-4-4-4-12 hex with a lowercase a–f.
        let is_lower_guid = |v: &str| {
            v.len() == 36
                && v.as_bytes()[8] == b'-'
                && v.as_bytes()[13] == b'-'
                && v.as_bytes()[18] == b'-'
                && v.as_bytes()[23] == b'-'
                && v.chars().any(|c| c.is_ascii_lowercase())
                && v.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        };

        let tables: Vec<String> = sql::query_scalar(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' \
             AND name NOT LIKE '\\_%' ESCAPE '\\'",
        )
        .fetch_all(db.pool())
        .await
        .expect("tables");

        // Columns that are lowercase-hyphenated BY DESIGN, not join keys:
        //  - `UserData.CustomDataKey` — real Jellyfin stores the key lowercase
        //    while `ItemId` is uppercase (verified against a real 10.11.8 DB).
        //  - `FerrofinPlaybackSessions.PlaySessionId` — an opaque self-referential
        //    session id (written and matched as the same raw string, never
        //    cross-joined to a Jellyfin-owned uppercase id).
        let allowed_lowercase: &[(&str, &str)] = &[
            ("UserData", "CustomDataKey"),
            ("FerrofinPlaybackSessions", "PlaySessionId"),
        ];

        let mut offenders = Vec::new();
        for t in &tables {
            let cols: Vec<String> =
                sql::query(sql::AssertSqlSafe(format!("PRAGMA table_info(\"{t}\")")))
                    .fetch_all(db.pool())
                    .await
                    .expect("cols")
                    .into_iter()
                    .filter(|r| r.get::<String, _>("type").eq_ignore_ascii_case("TEXT"))
                    .map(|r| r.get::<String, _>("name"))
                    .collect();
            for c in cols {
                if allowed_lowercase.contains(&(t.as_str(), c.as_str())) {
                    continue;
                }
                let vals: Vec<String> = sql::query_scalar(sql::AssertSqlSafe(format!(
                    "SELECT \"{c}\" FROM \"{t}\" WHERE \"{c}\" IS NOT NULL"
                )))
                .fetch_all(db.pool())
                .await
                .unwrap_or_default();
                if vals.iter().any(|v| is_lower_guid(v)) {
                    offenders.push(format!("{t}.{c}"));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "columns still holding lowercase hyphenated GUIDs after upgrade \
             (add them to 0007's UPPER block): {offenders:?}"
        );

        // And the specific links resolve: the alternate version is uppercase.
        let pv: Option<String> = sql::query_scalar(
            r#"SELECT "PrimaryVersionId" FROM "BaseItems" WHERE "PrimaryVersionId" IS NOT NULL LIMIT 1"#,
        )
        .fetch_optional(db.pool())
        .await
        .expect("pv");
        assert_eq!(
            pv.as_deref(),
            Some("00000000-0000-0000-0000-0000000000BB"),
            "PrimaryVersionId must be uppercased"
        );
        // The Live TV channel↔programme join key matches (both uppercase).
        let joined: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "FerrofinLiveTvPrograms" p
               JOIN "FerrofinLiveTvChannels" c ON c."Id" = p."ChannelId""#,
        )
        .fetch_one(db.pool())
        .await
        .expect("join");
        assert_eq!(
            joined, 1,
            "Live TV programme must still join to its channel"
        );
    }

    /// The pre-0007 snapshot is the only way back from a bad rebuild, so a
    /// snapshot that cannot be written must stop the open BEFORE the rebuild
    /// runs — never "migrate anyway and hope". A directory squatting on the
    /// backup's name makes the copy fail deterministically on every platform.
    #[tokio::test]
    async fn a_failed_pre_rebuild_snapshot_refuses_to_open_and_leaves_the_schema_alone() {
        use sqlx::ConnectOptions as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_pre_0007_database(&path).await;
        std::fs::create_dir(path.with_extension("db.pre-0007")).expect("squat on the backup");

        let err = Database::connect_sized(&url, Some(1))
            .await
            .expect_err("an unwritable snapshot must refuse the open");
        assert!(
            matches!(&err, crate::DbError::Backup { path, .. } if path.ends_with("ferrofin.db.pre-0007")),
            "unexpected error: {err}"
        );

        // Nothing past 0006 may have run: the refusal comes before `MIGRATOR.run`.
        let mut conn = SqliteConnectOptions::from_str(&url)
            .expect("options")
            .connect()
            .await
            .expect("raw connect");
        let at: i64 = sqlx::query_scalar(r#"SELECT MAX(version) FROM "_sqlx_migrations""#)
            .fetch_one(&mut conn)
            .await
            .expect("version");
        assert_eq!(at, 6, "the schema must be untouched after a refused open");
        sqlx::Connection::close(conn).await.expect("close");
        assert!(
            !path.with_extension("db.pre-0007.partial").exists(),
            "the half-written copy does not keep holding the disk"
        );
    }

    /// A retried upgrade keeps the snapshot its first attempt took before the
    /// table rebuilds: that attempt may have committed part of the chain, so
    /// the file now is not the file as it was. Only a complete snapshot ever
    /// has the final name, so keeping it is safe.
    #[tokio::test]
    async fn a_retried_upgrade_keeps_the_snapshot_its_first_attempt_took() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_pre_0007_database(&path).await;
        let first = path.with_extension("db.pre-0007");
        std::fs::write(&first, b"the first attempt's copy").expect("an earlier snapshot");

        Database::connect_sized(&url, Some(1))
            .await
            .expect("upgrade");
        // `assert!`, not `assert_eq!`: a replaced snapshot is a whole database.
        assert!(
            std::fs::read(&first).expect("read") == b"the first attempt's copy",
            "a retry must not replace the first attempt's snapshot"
        );
    }

    /// The snapshot before a table rebuild is taken through its temporary
    /// name: what an interrupted attempt left there is removed, and the
    /// snapshot is the complete database as it was before the rebuild.
    #[tokio::test]
    async fn the_pre_rebuild_snapshot_is_complete_and_replaces_an_interrupted_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_pre_0007_database(&path).await;
        let partial = path.with_extension("db.pre-0007.partial");
        std::fs::write(&partial, b"SQLite format 3\0cut short").expect("leftover");

        Database::connect_sized(&url, Some(1))
            .await
            .expect("upgrade");
        assert!(!partial.exists(), "the interrupted attempt is removed");
        assert_eq!(
            newest_migration(&path.with_extension("db.pre-0007")).await,
            Some(6),
            "the snapshot is the database before 0007"
        );
    }

    /// The seatbelt on the `foreign_keys = OFF` migration connection: a boot
    /// that applies a migration and ends with dangling child rows must refuse
    /// to open rather than serve a database whose integrity is already gone.
    /// The dangling row is planted with enforcement off — the same state a
    /// buggy rebuild would leave behind — and the rebuild carries it through.
    #[tokio::test]
    async fn dangling_child_rows_after_a_migration_refuse_the_open() {
        use sqlx::ConnectOptions as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_pre_0007_database(&path).await;

        let mut conn = SqliteConnectOptions::from_str(&url)
            .expect("options")
            .foreign_keys(false)
            .connect()
            .await
            .expect("connect with enforcement off");
        // A provider id of a missing item: no migration removes it (0044
        // deletes only the rows of missing users and `AncestorIds` of missing
        // items), so it reaches the check.
        sqlx::query(
            r#"INSERT INTO "BaseItemProviders" ("ItemId","ProviderId","ProviderValue")
               VALUES ('ffffffff-ffff-ffff-ffff-ffffffffffff','Tmdb','1')"#,
        )
        .execute(&mut conn)
        .await
        .expect("plant a provider id whose item does not exist");
        sqlx::Connection::close(conn).await.expect("close");

        let err = Database::connect_sized(&url, Some(1))
            .await
            .expect_err("a foreign-key violation after migrating must refuse the open");
        assert!(
            matches!(
                &err,
                crate::DbError::MigrationIntegrity { violations: 1, tables }
                    if tables == "BaseItemProviders → BaseItems: 1"
            ),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn cpu_max_parses_to_usable_cores() {
        assert_eq!(quota_cores_from_cpu_max("400000 100000"), Some(4)); // --cpus=4
        assert_eq!(quota_cores_from_cpu_max("150000 100000"), Some(2)); // 1.5 rounds up
        assert_eq!(quota_cores_from_cpu_max("100000 100000"), Some(1));
        assert_eq!(quota_cores_from_cpu_max("max 100000"), None); // unlimited
        assert_eq!(quota_cores_from_cpu_max("garbage"), None);
        assert_eq!(quota_cores_from_cpu_max(""), None);
        assert_eq!(quota_cores(-1, 100_000), None); // cgroup v1 unlimited sentinel
        // A quota never inflates the pool above it, and never below 1.
        assert!(default_pool_size() >= 1);
    }

    #[tokio::test]
    async fn connect_and_migrate_creates_expected_tables() {
        let db = Database::connect_in_memory()
            .await
            .expect("in-memory connect");
        db.run_migrations().await.expect("migrations apply");

        let names: Vec<String> =
            sql::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(db.pool())
                .await
                .expect("query sqlite_master");

        for table in EXPECTED_TABLES {
            assert!(
                names.iter().any(|n| n == table),
                "missing expected table `{table}`"
            );
        }
    }

    #[tokio::test]
    async fn migration_is_idempotent() {
        let db = Database::connect_in_memory()
            .await
            .expect("in-memory connect");
        db.run_migrations().await.expect("first run");
        db.run_migrations().await.expect("second run is a no-op");
    }

    #[tokio::test]
    async fn seeds_placeholder_base_item() {
        let db = Database::connect_in_memory()
            .await
            .expect("in-memory connect");
        db.run_migrations().await.expect("migrations apply");

        let kind: String = sql::query_scalar(
            "SELECT \"Type\" FROM \"BaseItems\" \
             WHERE \"Id\" = '00000000-0000-0000-0000-000000000001'",
        )
        .fetch_one(db.pool())
        .await
        .expect("placeholder row exists");
        assert_eq!(kind, "PLACEHOLDER");
    }

    #[tokio::test]
    async fn concurrent_writes_serialize_through_the_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}", dir.path().join("w.db").display());
        let db = Database::connect_sized(&url, Some(4))
            .await
            .expect("file connect");
        db.run_migrations().await.expect("migrations apply");

        // 16 concurrent writes race for the single writer connection; every
        // one must land (queued, not SQLITE_BUSY-dropped).
        let mut handles = Vec::new();
        for i in 0..16 {
            let db = db.clone();
            handles.push(tokio::spawn(async move {
                sql::query(
                    r#"INSERT INTO "ActivityLogs"
                       ("Name","Type","UserId","DateCreated","LogSeverity","RowVersion")
                       VALUES (?1,'test','00000000-0000-0000-0000-000000000001',
                               '2026-01-01 00:00:00',0,0)"#,
                )
                .bind(format!("row-{i}"))
                .execute(db.writer())
                .await
            }));
        }
        for h in handles {
            h.await.expect("task").expect("insert lands");
        }
        let count: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "ActivityLogs""#)
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(count, 16);
    }

    #[tokio::test]
    async fn write_lands_while_readers_hold_connections() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}", dir.path().join("rw.db").display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("file connect");
        db.run_migrations().await.expect("migrations apply");

        // Saturate the 2-connection reader pool with slow-ish reads while a
        // write goes through the dedicated writer — the write must not wait on
        // (or error against) the reader pool. WAL keeps them independent.
        let readers: Vec<_> = Vec::from_fn(2, |_| {
            let db = db.clone();
            tokio::spawn(async move {
                // A long JOIN-ish scan holds a reader connection a while.
                let _: i64 = sql::query_scalar(
                    r#"SELECT COUNT(*) FROM "BaseItems" a, "BaseItems" b, "BaseItems" c"#,
                )
                .fetch_one(db.pool())
                .await
                .expect("read");
                0
            })
        });
        sql::query(
            r#"INSERT INTO "ActivityLogs"
               ("Name","Type","UserId","DateCreated","LogSeverity","RowVersion")
               VALUES ('during-read','test','00000000-0000-0000-0000-000000000001',
                       '2026-01-01 00:00:00',0,0)"#,
        )
        .execute(db.writer())
        .await
        .expect("write lands while readers are busy");
        for r in readers {
            r.await.expect("reader task");
        }
    }

    /// `jellyfin_migration_applied` reads Jellyfin's own history: false with no
    /// `__EFMigrationsHistory` (a Ferrofin-native database) or for an id the
    /// table does not hold, true for one it does.
    #[rstest::rstest]
    #[case::no_history_table(None, false)]
    #[case::another_id(Some("20260910120000_MigrateRatingLevels"), false)]
    #[case::recorded(Some("20260915120000_MigrateRatingLevels"), true)]
    #[tokio::test]
    async fn jellyfin_migration_applied_reads_the_ef_history(
        #[case] recorded: Option<&str>,
        #[case] expected: bool,
    ) {
        let db = Database::connect_in_memory()
            .await
            .expect("in-memory connect");
        if let Some(id) = recorded {
            sql::query(
                r#"CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT, "ProductVersion" TEXT)"#,
            )
            .execute(db.writer())
            .await
            .expect("history table");
            sql::query(r#"INSERT INTO "__EFMigrationsHistory" VALUES (?1, '10.0.0')"#)
                .bind(id)
                .execute(db.writer())
                .await
                .expect("history row");
        }
        assert_eq!(
            db.jellyfin_migration_applied("20260915120000_MigrateRatingLevels")
                .await
                .expect("history read"),
            expected
        );
    }

    #[tokio::test]
    async fn in_memory_writer_and_reader_share_one_database() {
        let db = Database::connect_in_memory()
            .await
            .expect("in-memory connect");
        db.run_migrations().await.expect("migrations apply");
        // A write through the writer pool must be visible to the reader pool —
        // for in-memory they are the same single connection by construction.
        sql::query(
            r#"INSERT INTO "ActivityLogs"
               ("Name","Type","UserId","DateCreated","LogSeverity","RowVersion")
               VALUES ('shared','test','00000000-0000-0000-0000-000000000001',
                       '2026-01-01 00:00:00',0,0)"#,
        )
        .execute(db.writer())
        .await
        .expect("insert");
        let count: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "ActivityLogs""#)
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn in_memory_schema_survives_a_replaced_connection() {
        let db = Database::connect_in_memory()
            .await
            .expect("in-memory connect");
        db.run_migrations().await.expect("migrations apply");
        // Take the pool's only connection out of it and close it fully, so the
        // next acquire must open a fresh one. `close().await` waits for the
        // worker to release the SQLite handle, so the database would be gone by
        // then without the keeper holding the shared cache open; the next query
        // would see "no such table".
        {
            use sqlx::Connection as _;
            let pool = db.sqlite_pool().expect("SQLite");
            let conn = pool.acquire().await.expect("acquire");
            conn.detach().close().await.expect("close");
        }
        // A brand-new pooled connection must still find the migrated schema.
        sql::query(r#"SELECT COUNT(*) FROM "BaseItems""#)
            .fetch_one(db.pool())
            .await
            .expect("BaseItems still exists after the connection was replaced");
    }

    #[tokio::test]
    async fn in_memory_handles_are_isolated() {
        let a = Database::connect_in_memory().await.expect("a connect");
        let b = Database::connect_in_memory().await.expect("b connect");
        a.run_migrations().await.expect("a migrations");
        // b has its own uniquely-named database: a's migrated tables are absent
        // there, so the two handles never share a shared-cache database.
        let on_b = sql::query(r#"SELECT 1 FROM "BaseItems""#)
            .fetch_optional(b.pool())
            .await;
        assert!(on_b.is_err(), "handles must not share a database: {on_b:?}");
    }

    #[tokio::test]
    async fn item_counts_group_by_type() {
        let db = Database::connect_in_memory()
            .await
            .expect("in-memory connect");
        db.run_migrations().await.expect("migrations apply");

        // Two movies + one episode on top of the seeded PLACEHOLDER row.
        for (id, ty) in [
            ("00000000-0000-0000-0000-0000000000a1", "Movie"),
            ("00000000-0000-0000-0000-0000000000a2", "Movie"),
            ("00000000-0000-0000-0000-0000000000b1", "Episode"),
        ] {
            sql::query(
                r#"INSERT INTO "BaseItems"
                   ("Id","IsFolder","IsInMixedFolder","IsLocked","IsMovie",
                    "IsRepeat","IsSeries","IsVirtualItem","Name","Type")
                   VALUES (?1,0,0,0,0,0,0,0,?2,?2)"#,
            )
            .bind(id)
            .bind(ty)
            .execute(db.writer())
            .await
            .expect("insert base item");
        }

        let counts: std::collections::HashMap<String, i64> = db
            .item_counts_by_type()
            .await
            .expect("counts")
            .into_iter()
            .collect();
        assert_eq!(counts.get("Movie"), Some(&2));
        assert_eq!(counts.get("Episode"), Some(&1));
        assert_eq!(counts.get("PLACEHOLDER"), Some(&1));
    }

    /// The committed 10.11.8 schema fixture.
    const SCHEMA_10_11_8: &str = include_str!("../tests/data/jellyfin-10.11.8-schema.sql");
    /// The committed 12.0 schema fixture.
    const SCHEMA_12_0: &str = include_str!("../tests/data/jellyfin-12.0-schema.sql");
    /// The committed 12.2 schema fixture (12.0's plus the partial `OwnerId` pair).
    const SCHEMA_12_2: &str = include_str!("../tests/data/jellyfin-12.2-schema.sql");
    /// 12.0's `MigrateRatingLevels` id, which 12.1 and 12.2 re-dated.
    const RATING_LEVELS_12_0: &str = "20260302090000_MigrateRatingLevels";

    /// Creates a file-backed database shaped exactly like a real Jellyfin one:
    /// a committed schema fixture plus the EF migration rows.
    async fn seed_jellyfin_fixture(path: &std::path::Path, migrations: &[&str]) {
        seed_jellyfin_fixture_with(path, SCHEMA_10_11_8, migrations).await;
    }

    async fn seed_jellyfin_fixture_with(path: &std::path::Path, schema: &str, migrations: &[&str]) {
        use sqlx::ConnectOptions;
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .connect()
            .await
            .expect("open fixture db");
        sqlx::raw_sql(sqlx::AssertSqlSafe(schema))
            .execute(&mut conn)
            .await
            .expect("apply fixture schema");
        for id in migrations {
            sqlx::query(
                r#"INSERT INTO "__EFMigrationsHistory" ("MigrationId", "ProductVersion")
                   VALUES (?1, '10.11.8.0')"#,
            )
            .bind(id)
            .execute(&mut conn)
            .await
            .expect("insert EF migration row");
        }
        sqlx::Connection::close(conn).await.expect("close");
    }

    /// Every migration's version, in order. Not `1..=head`: the numbers may skip
    /// one that an open change has taken and has not merged yet.
    fn chain_versions() -> Vec<i64> {
        MIGRATOR.iter().map(|m| m.version).collect()
    }

    async fn recorded_versions(db: &Database) -> Vec<i64> {
        sql::query_scalar(r#"SELECT version FROM "_sqlx_migrations" ORDER BY version"#)
            .fetch_all(db.pool())
            .await
            .expect("sqlx history")
    }

    async fn table_exists(db: &Database, name: &str) -> bool {
        sql::query_scalar::<i64>(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        )
        .bind(name)
        .fetch_one(db.pool())
        .await
        .expect("sqlite_master")
            > 0
    }

    /// Statistics an earlier `OptimizeDatabaseTask` (`PRAGMA optimize`) or a
    /// hand-run `ANALYZE` left behind are dropped on the next boot, `stat4`
    /// with `stat1`, and a boot with none to drop opens as before.
    #[tokio::test]
    async fn every_boot_drops_the_planner_statistics() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}", dir.path().join("ferrofin.db").display());
        let db = Database::connect(&url).await.expect("connect");
        // The placeholder `BaseItems` row gives `ANALYZE` an indexed table to sample.
        sql::query("ANALYZE")
            .execute(db.writer())
            .await
            .expect("analyze");
        assert!(table_exists(&db, "sqlite_stat1").await);
        assert!(table_exists(&db, "sqlite_stat4").await);
        db.close().await;

        for _ in 0..2 {
            let db = Database::connect(&url).await.expect("reopen");
            assert!(!table_exists(&db, "sqlite_stat1").await);
            assert!(!table_exists(&db, "sqlite_stat4").await);
            db.close().await;
        }
    }

    #[test]
    fn the_convergence_migration_is_never_baselined() {
        for generation in &JELLYFIN_GENERATIONS {
            assert!(
                !generation.baselined_versions.contains(&33),
                "{}: 0033 must run on every path",
                generation.name
            );
            assert!(generation.baselined_versions.contains(&7));
            // `0010` would date Jellyfin's undated played rows with the adoption time.
            assert!(
                generation.baselined_versions.contains(&10),
                "{}: 0010 must not run on an adopted database",
                generation.name
            );
            // `0054` would clear a position a client set on a song through the API.
            assert!(
                generation.baselined_versions.contains(&54),
                "{}: 0054 must not run on an adopted database",
                generation.name
            );
        }
        let by_name = |name: &str| {
            JELLYFIN_GENERATIONS
                .iter()
                .find(|g| g.name == name)
                .expect("generation")
        };
        assert!(by_name("12.0.0").baselined_versions.contains(&32));
        assert!(by_name("12.1.0").baselined_versions.contains(&32));
        assert!(by_name("12.2.0").baselined_versions.contains(&32));
        assert!(!by_name("10.11.8").baselined_versions.contains(&32));
        assert!(!by_name("10.11.11").baselined_versions.contains(&32));
        // `0030` is baselined exactly where Jellyfin already owns the column.
        assert!(!by_name("10.11.8").baselined_versions.contains(&30));
        assert!(by_name("10.11.11").baselined_versions.contains(&30));
        assert!(by_name("12.0.0").baselined_versions.contains(&30));
        assert!(by_name("12.2.0").baselined_versions.contains(&30));
        // Retention (`0035`), intro skipper (`0036`–`0038`), the duplicate-index
        // drop (`0039`), the fresh-install convergence (`0041`), the orphan
        // clean-up (`0042`) and the by-name `IsFolder` repair (`0043`) run on
        // every path.
        for generation in &JELLYFIN_GENERATIONS {
            for version in [35, 36, 37, 38, 39, 41, 42, 43] {
                assert!(
                    !generation.baselined_versions.contains(&version),
                    "{}: {version:04} must run on every path",
                    generation.name
                );
            }
            // `0040` (12.2's partial `OwnerId` pair) is the 12.2 shape only.
            assert_eq!(
                generation.baselined_versions.contains(&40),
                generation.name == "12.2.0",
                "{}: 0040 is baselined for 12.2.0 alone",
                generation.name
            );
        }
    }

    /// A retried adoption keeps the `.pre-ferrofin` copy its first attempt
    /// took, and one cut short (only ever under its temporary name) is redone.
    #[tokio::test]
    async fn a_retried_adoption_keeps_its_first_copy_and_redoes_an_interrupted_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture(&path, &JELLYFIN_10_11_8_MIGRATIONS).await;
        let copy = path.with_extension("db.pre-ferrofin");
        std::fs::write(&copy, b"the first attempt's copy").expect("an earlier copy");
        let url = format!("sqlite://{}", path.display());
        drop(Database::connect_sized(&url, Some(1)).await.expect("adopt"));
        assert!(
            std::fs::read(&copy).expect("read") == b"the first attempt's copy",
            "a retry must not replace the first attempt's copy"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture(&path, &JELLYFIN_10_11_8_MIGRATIONS).await;
        let partial = path.with_extension("db.pre-ferrofin.partial");
        std::fs::write(&partial, b"SQLite format 3\0cut short").expect("leftover");
        let url = format!("sqlite://{}", path.display());
        drop(Database::connect_sized(&url, Some(1)).await.expect("adopt"));
        assert!(!partial.exists(), "the interrupted attempt is removed");
        let ef_rows: i64 = {
            use sqlx::ConnectOptions as _;
            let mut conn = SqliteConnectOptions::new()
                .filename(path.with_extension("db.pre-ferrofin"))
                .read_only(true)
                .connect()
                .await
                .expect("open the copy");
            sqlx::query_scalar(r#"SELECT COUNT(*) FROM "__EFMigrationsHistory""#)
                .fetch_one(&mut conn)
                .await
                .expect("the copy is the unadopted database")
        };
        assert_eq!(ef_rows, 68);
    }

    #[tokio::test]
    async fn adopts_a_jellyfin_10_11_8_database_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture(&path, &JELLYFIN_10_11_8_MIGRATIONS).await;

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("adoption succeeds");

        // Shape migrations baselined, everything else actually applied.
        let versions = recorded_versions(&db).await;
        assert_eq!(versions, chain_versions(), "every migration recorded");
        assert!(versions.contains(&7));
        assert!(versions.contains(&32) && versions.contains(&33));
        // 0032 EXECUTED here (the 10.11.8 shape had to be converged), so the
        // pre-rebuild snapshot exists; the adoption record names the generation.
        assert!(path.with_extension("db.pre-0032").exists());
        assert_eq!(
            db.adoption_state().await.expect("adoption state"),
            Some(AdoptionState {
                generation: "10.11.8".into(),
                membership_import_done: false
            })
        );
        assert!(!table_exists(&db, "sqlite_stat1").await);

        // Jellyfin's bookkeeping untouched; safety copy exists.
        let ef_rows: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "__EFMigrationsHistory""#)
            .fetch_one(db.pool())
            .await
            .expect("ef rows");
        assert_eq!(ef_rows, 68);
        assert!(path.with_extension("db.pre-ferrofin").exists());

        // Second open is a clean no-op (already adopted).
        drop(db);
        Database::connect_sized(&url, Some(2))
            .await
            .expect("re-open after adoption");
    }

    /// Jellyfin leaves a played row without a date on purpose: marking one
    /// version played marks its alternates played without a date
    /// (`Video.PropagatePlayedState`), as does a `Played`-only
    /// `POST /UserItems/{id}/UserData`. Adoption keeps the `NULL`: `0010`,
    /// which dates Ferrofin's own early watch history, is recorded for an
    /// adopted database without running.
    #[tokio::test]
    async fn adoption_keeps_a_played_row_without_a_date() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture(&path, &JELLYFIN_10_11_8_MIGRATIONS).await;
        {
            use sqlx::ConnectOptions;
            let mut conn = SqliteConnectOptions::new()
                .filename(&path)
                .connect()
                .await
                .expect("open fixture db");
            sqlx::raw_sql(
                r#"INSERT INTO "Users"
                    ("Id","AuthenticationProviderId","DisplayCollectionsView","DisplayMissingEpisodes",
                     "EnableAutoLogin","EnableLocalPassword","EnableNextEpisodeAutoPlay",
                     "EnableUserPreferenceAccess","HidePlayedInLatest","InternalId",
                     "InvalidLoginAttemptCount","MaxActiveSessions","MustUpdatePassword",
                     "PasswordResetProviderId","PlayDefaultAudioTrack","RememberAudioSelections",
                     "RememberSubtitleSelections","RowVersion","SubtitleMode","SyncPlayAccess","Username")
                   VALUES ('EEF5FFE4-B970-4ED2-8CE8-F1881E032051','auth',0,0,0,0,1,1,1,1,0,0,0,
                           'reset',1,1,1,0,0,0,'viewer');
                   INSERT INTO "BaseItems" ("Id","IsFolder","IsInMixedFolder","IsLocked","IsMovie",
                     "IsRepeat","IsSeries","IsVirtualItem","Type")
                   VALUES ('00000000-0000-0000-0000-0000000000AA',0,0,0,1,0,0,0,
                           'MediaBrowser.Controller.Entities.Movies.Movie'),
                          ('00000000-0000-0000-0000-0000000000BB',0,0,0,1,0,0,0,
                           'MediaBrowser.Controller.Entities.Movies.Movie');
                   INSERT INTO "UserData" ("ItemId","UserId","CustomDataKey","IsFavorite",
                     "LastPlayedDate","PlayCount","PlaybackPositionTicks","Played")
                   VALUES ('00000000-0000-0000-0000-0000000000AA',
                           'EEF5FFE4-B970-4ED2-8CE8-F1881E032051','aa',0,
                           '2025-05-05 20:15:00.1234567',1,0,1),
                          ('00000000-0000-0000-0000-0000000000BB',
                           'EEF5FFE4-B970-4ED2-8CE8-F1881E032051','bb',0,NULL,0,0,1);"#,
            )
            .execute(&mut conn)
            .await
            .expect("seed a played version and its alternate");
            sqlx::Connection::close(conn).await.expect("close");
        }

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("adoption succeeds");
        let dates: Vec<(String, Option<String>)> =
            sql::query_as(r#"SELECT "CustomDataKey", "LastPlayedDate" FROM "UserData" ORDER BY 1"#)
                .fetch_all(db.pool())
                .await
                .expect("user data");
        assert_eq!(
            dates,
            [
                (
                    "aa".to_owned(),
                    Some("2025-05-05 20:15:00.1234567".to_owned())
                ),
                ("bb".to_owned(), None),
            ],
            "adoption dates no play Jellyfin left undated"
        );
        // Baselined rows are recorded with no execution time.
        let ran_for: i64 = sql::query_scalar(
            r#"SELECT execution_time FROM "_sqlx_migrations" WHERE version = 10"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("0010 is recorded");
        assert_eq!(ran_for, 0, "0010 is recorded without running");
    }

    /// A position a client set on a song through `POST /UserItems/{id}/UserData`
    /// is one Jellyfin keeps, so adoption keeps it: `0054`, which clears the
    /// positions Ferrofin builds before v1.4.0 saved for songs, is recorded for
    /// an adopted database without running.
    #[tokio::test]
    async fn adoption_keeps_a_songs_position() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture(&path, &JELLYFIN_10_11_8_MIGRATIONS).await;
        {
            use sqlx::ConnectOptions;
            let mut conn = SqliteConnectOptions::new()
                .filename(&path)
                .connect()
                .await
                .expect("open fixture db");
            sqlx::raw_sql(
                r#"INSERT INTO "Users"
                    ("Id","AuthenticationProviderId","DisplayCollectionsView","DisplayMissingEpisodes",
                     "EnableAutoLogin","EnableLocalPassword","EnableNextEpisodeAutoPlay",
                     "EnableUserPreferenceAccess","HidePlayedInLatest","InternalId",
                     "InvalidLoginAttemptCount","MaxActiveSessions","MustUpdatePassword",
                     "PasswordResetProviderId","PlayDefaultAudioTrack","RememberAudioSelections",
                     "RememberSubtitleSelections","RowVersion","SubtitleMode","SyncPlayAccess","Username")
                   VALUES ('EEF5FFE4-B970-4ED2-8CE8-F1881E032051','auth',0,0,0,0,1,1,1,1,0,0,0,
                           'reset',1,1,1,0,0,0,'listener');
                   INSERT INTO "BaseItems" ("Id","IsFolder","IsInMixedFolder","IsLocked","IsMovie",
                     "IsRepeat","IsSeries","IsVirtualItem","Type")
                   VALUES ('00000000-0000-0000-0000-0000000000AA',0,0,0,0,0,0,0,
                           'MediaBrowser.Controller.Entities.Audio.Audio');
                   INSERT INTO "UserData" ("ItemId","UserId","CustomDataKey","IsFavorite",
                     "PlayCount","PlaybackPositionTicks","Played")
                   VALUES ('00000000-0000-0000-0000-0000000000AA',
                           'EEF5FFE4-B970-4ED2-8CE8-F1881E032051','aa',0,1,2000000000,0);"#,
            )
            .execute(&mut conn)
            .await
            .expect("seed a song with a position");
            sqlx::Connection::close(conn).await.expect("close");
        }

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("adoption succeeds");
        let position: i64 = sql::query_scalar(r#"SELECT "PlaybackPositionTicks" FROM "UserData""#)
            .fetch_one(db.pool())
            .await
            .expect("user data");
        assert_eq!(
            position, 2_000_000_000,
            "adoption keeps the song's position"
        );
        let ran_for: i64 = sql::query_scalar(
            r#"SELECT execution_time FROM "_sqlx_migrations" WHERE version = 54"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("0054 is recorded");
        assert_eq!(ran_for, 0, "0054 is recorded without running");
    }

    /// A Ferrofin-native database keeps `0010`'s backfill: there a played row
    /// without a date is history an early build failed to date at playback
    /// start.
    #[tokio::test]
    async fn a_native_database_dates_its_undated_played_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin.db");
        let url = seed_pre_0007_database(&path).await;
        let db = Database::connect_sized(&url, Some(1))
            .await
            .expect("upgrade");
        let dated: Vec<bool> =
            sql::query_scalar(r#"SELECT "LastPlayedDate" IS NOT NULL FROM "UserData""#)
                .fetch_all(db.pool())
                .await
                .expect("user data");
        assert_eq!(dated, [true], "0010 dated the native played row");
    }

    /// Applies the two 10.11.10 schema steps to a seeded 10.11.8 fixture, the
    /// way EF Core does (`AddColumn` with a default, then the unique index).
    async fn add_normalized_username(path: &std::path::Path) {
        use sqlx::ConnectOptions;
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .connect()
            .await
            .expect("open fixture db");
        sqlx::raw_sql(
            r#"ALTER TABLE "Users" ADD "NormalizedUsername" TEXT NOT NULL DEFAULT '';
               UPDATE "Users" SET "NormalizedUsername" = 'MÜNCHEN' WHERE "Id" = 'original';
               CREATE UNIQUE INDEX "IX_Users_NormalizedUsername"
                   ON "Users" ("NormalizedUsername");"#,
        )
        .execute(&mut conn)
        .await
        .expect("apply 10.11.10 additions");
        sqlx::Connection::close(conn).await.expect("close");
    }

    #[rstest::rstest]
    #[case(false)]
    #[case(true)]
    #[tokio::test]
    async fn adoption_converges_old_and_new_username_schemas(#[case] newer: bool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let mut ids = JELLYFIN_10_11_8_MIGRATIONS.to_vec();
        if newer {
            ids.extend(JELLYFIN_10_11_X_ADDITIVE_MIGRATIONS);
        }
        seed_jellyfin_fixture(&path, &ids).await;
        {
            use sqlx::ConnectOptions;
            let mut conn = SqliteConnectOptions::new()
                .filename(&path)
                .connect()
                .await
                .unwrap();
            sqlx::query(r#"INSERT INTO "Users"
                ("Id","AuthenticationProviderId","DisplayCollectionsView","DisplayMissingEpisodes",
                 "EnableAutoLogin","EnableLocalPassword","EnableNextEpisodeAutoPlay",
                 "EnableUserPreferenceAccess","HidePlayedInLatest","InternalId",
                 "InvalidLoginAttemptCount","MaxActiveSessions","MustUpdatePassword",
                 "PasswordResetProviderId","PlayDefaultAudioTrack","RememberAudioSelections",
                 "RememberSubtitleSelections","RowVersion","SubtitleMode","SyncPlayAccess","Username","Password")
                VALUES ('original','auth',0,0,0,0,1,1,1,1,0,0,0,'reset',1,1,1,0,0,0,'münchen','original-hash')"#)
                .execute(&mut conn).await.unwrap();
            sqlx::Connection::close(conn).await.unwrap();
        }
        if newer {
            add_normalized_username(&path).await;
        }

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("adoption succeeds");

        // The normalized key and its unique index survive adoption.
        let column: Option<i64> = sql::query_scalar(
            "SELECT 1 FROM pragma_table_info('Users') WHERE name = 'NormalizedUsername'",
        )
        .fetch_optional(db.pool())
        .await
        .expect("column probe");
        assert!(
            column.is_some(),
            "NormalizedUsername column must be retained"
        );
        let index: Option<i64> = sql::query_scalar(
            "SELECT 1 FROM sqlite_master WHERE type = 'index' \
             AND name = 'IX_Users_NormalizedUsername'",
        )
        .fetch_optional(db.pool())
        .await
        .expect("index probe");
        assert!(
            index.is_some(),
            "IX_Users_NormalizedUsername must be retained"
        );

        // Jellyfin's own bookkeeping stays untouched (71 rows), and the
        // pre-adoption copy holds the original.
        let ef_rows: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "__EFMigrationsHistory""#)
            .fetch_one(db.pool())
            .await
            .expect("ef rows");
        assert_eq!(ef_rows, if newer { 71 } else { 68 });
        let original: (String, String, String) = sql::query_as(
            "SELECT Id, Username, Password FROM Users WHERE NormalizedUsername = 'MÜNCHEN'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(
            original,
            ("original".into(), "münchen".into(), "original-hash".into())
        );
        assert!(path.with_extension("db.pre-ferrofin").exists());

        // New accounts populate the normalized key and do not collide.
        for (id, name) in [("A", "alice"), ("B", "bob")] {
            sql::query(
                r#"INSERT INTO "Users" ("Id","AuthenticationProviderId","DisplayCollectionsView",
                   "DisplayMissingEpisodes","EnableAutoLogin","EnableLocalPassword",
                   "EnableNextEpisodeAutoPlay","EnableUserPreferenceAccess","HidePlayedInLatest",
                   "InternalId","InvalidLoginAttemptCount","MaxActiveSessions","MustUpdatePassword",
                   "PasswordResetProviderId","PlayDefaultAudioTrack","RememberAudioSelections",
                   "RememberSubtitleSelections","RowVersion","SubtitleMode","SyncPlayAccess",
                   "Username","NormalizedUsername")
                   VALUES (?1,'auth',0,0,0,0,1,1,1,
                           (SELECT COALESCE(MAX("InternalId"),0)+1 FROM "Users"),
                           0,0,0,'reset',1,1,1,0,0,0,?2,?3)"#,
            )
            .bind(id)
            .bind(name)
            .bind(ferrofin_util::string_extensions::upper_invariant(name))
            .execute(db.writer())
            .await
            .expect("insert user with NormalizedUsername");
        }

        drop(db);
        Database::connect_sized(&url, Some(2))
            .await
            .expect("re-open after adoption");
    }

    /// Jellyfin's `UpdateNormalizedUsername` saves every user it changes, and EF
    /// bumps each one's `RowVersion`. Upgrading 10.11.8 changes every key (from
    /// `AddNormalizedUsername`'s ''), an all-caps name's included; a 10.11.11
    /// database already ran it, so adopting one bumps nothing.
    #[rstest::rstest]
    #[case::from_10_11_8(false, [4, 1, 8])]
    #[case::from_10_11_11(true, [3, 0, 7])]
    #[tokio::test]
    async fn adoption_bumps_row_versions_as_update_normalized_username_does(
        #[case] newer: bool,
        #[case] expected: [i64; 3],
    ) {
        use sqlx::ConnectOptions;
        async fn read(db: &Database) -> Vec<(String, i64)> {
            sql::query_as(r#"SELECT "NormalizedUsername", "RowVersion" FROM "Users" ORDER BY "Id""#)
                .fetch_all(db.pool())
                .await
                .expect("users")
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let mut ids = JELLYFIN_10_11_8_MIGRATIONS.to_vec();
        if newer {
            ids.extend(JELLYFIN_10_11_X_ADDITIVE_MIGRATIONS);
        }
        seed_jellyfin_fixture(&path, &ids).await;
        let users = [("a", "münchen", 3), ("b", "ı", 0), ("c", "ADMIN", 7)];
        let mut conn = SqliteConnectOptions::new()
            .filename(&path)
            .connect()
            .await
            .expect("open fixture db");
        if newer {
            sqlx::query(r#"ALTER TABLE "Users" ADD "NormalizedUsername" TEXT NOT NULL DEFAULT ''"#)
                .execute(&mut conn)
                .await
                .expect("add column");
        }
        for (internal_id, (id, name, row_version)) in (1_i64..).zip(users) {
            sqlx::query(
                r#"INSERT INTO "Users" ("Id","AuthenticationProviderId","DisplayCollectionsView",
                   "DisplayMissingEpisodes","EnableAutoLogin","EnableLocalPassword",
                   "EnableNextEpisodeAutoPlay","EnableUserPreferenceAccess","HidePlayedInLatest",
                   "InternalId","InvalidLoginAttemptCount","MaxActiveSessions","MustUpdatePassword",
                   "PasswordResetProviderId","PlayDefaultAudioTrack","RememberAudioSelections",
                   "RememberSubtitleSelections","RowVersion","SubtitleMode","SyncPlayAccess",
                   "Username")
                   VALUES (?1,'auth',0,0,0,0,1,1,1,?2,0,0,0,'reset',1,1,1,?3,0,0,?4)"#,
            )
            .bind(id)
            .bind(internal_id)
            .bind(row_version)
            .bind(name)
            .execute(&mut conn)
            .await
            .expect("insert user");
            if newer {
                sqlx::query(r#"UPDATE "Users" SET "NormalizedUsername" = ?2 WHERE "Id" = ?1"#)
                    .bind(id)
                    .bind(ferrofin_util::string_extensions::upper_invariant(name))
                    .execute(&mut conn)
                    .await
                    .expect("Jellyfin's key");
            }
        }
        if newer {
            sqlx::query(
                r#"CREATE UNIQUE INDEX "IX_Users_NormalizedUsername" ON "Users" ("NormalizedUsername")"#,
            )
            .execute(&mut conn)
            .await
            .expect("unique index");
        }
        sqlx::Connection::close(conn).await.expect("close");

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(1))
            .await
            .expect("adoption succeeds");
        let want: Vec<(String, i64)> = ["MÜNCHEN", "ı", "ADMIN"]
            .into_iter()
            .map(str::to_owned)
            .zip(expected)
            .collect();
        assert_eq!(read(&db).await, want);
        // Once: the next boot finds the repair done.
        drop(db);
        let db = Database::connect_sized(&url, Some(1))
            .await
            .expect("re-open");
        assert_eq!(read(&db).await, want);
    }

    #[rstest::rstest]
    #[case(1)]
    #[case(2)]
    #[tokio::test]
    async fn refuses_partial_normalized_username_history(#[case] additions: usize) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jellyfin.db");
        let mut ids = JELLYFIN_10_11_8_MIGRATIONS.to_vec();
        ids.extend(&JELLYFIN_10_11_X_ADDITIVE_MIGRATIONS[..additions]);
        seed_jellyfin_fixture(&path, &ids).await;
        let err = Database::connect_sized(&format!("sqlite://{}", path.display()), Some(1))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            crate::DbError::UnsupportedJellyfinDatabase { .. }
        ));
        assert!(!path.with_extension("db.pre-ferrofin").exists());
    }

    #[rstest::rstest]
    #[case(false)]
    #[case(true)]
    #[tokio::test]
    async fn upgrading_version_29_preserves_users_and_checks_collisions(#[case] collision: bool) {
        use sqlx::{ConnectOptions, Connection};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ferrofin.db");
        let mut conn = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(false)
            .connect()
            .await
            .unwrap();
        let old = sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Owned(
                MIGRATOR
                    .iter()
                    .filter(|m| m.version <= 29)
                    .cloned()
                    .collect(),
            ),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        old.run(&mut conn).await.unwrap();
        for (id, name) in [
            ("a", "münchen"),
            ("b", if collision { "MÜNCHEN" } else { "ı" }),
        ] {
            sqlx::query(r#"INSERT INTO "Users"
                ("Id","AuthenticationProviderId","DisplayCollectionsView","DisplayMissingEpisodes",
                 "EnableAutoLogin","EnableLocalPassword","EnableNextEpisodeAutoPlay",
                 "EnableUserPreferenceAccess","HidePlayedInLatest","InternalId",
                 "InvalidLoginAttemptCount","MaxActiveSessions","MustUpdatePassword",
                 "PasswordResetProviderId","PlayDefaultAudioTrack","RememberAudioSelections",
                 "RememberSubtitleSelections","RowVersion","SubtitleMode","SyncPlayAccess","Username","Password")
                VALUES (?1,'auth',0,0,0,0,1,1,1,1,0,0,0,'reset',1,1,1,0,0,0,?2,'original-hash')"#)
                .bind(id).bind(name).execute(&mut conn).await.unwrap();
        }
        sqlx::query(r#"INSERT INTO "Permissions" ("Kind", "RowVersion", "UserId", "Value") VALUES (0, 1, 'a', 1)"#)
            .execute(&mut conn).await.unwrap();
        let previous_checksums: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        conn.close().await.unwrap();
        let url = format!("sqlite://{}", path.display());
        let opened = Database::connect_sized(&url, Some(1)).await;
        if collision {
            assert!(matches!(
                opened,
                Err(crate::DbError::UsernameCollision { .. })
            ));
            let mut conn = SqliteConnectOptions::new()
                .filename(&path)
                .connect()
                .await
                .unwrap();
            let applied: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(applied, 29, "collision refused before SQL migrations");
            let column: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM pragma_table_info('Users') WHERE name = 'NormalizedUsername'",
            )
            .fetch_optional(&mut conn)
            .await
            .unwrap();
            assert!(column.is_none());
            return;
        }
        let db = opened.unwrap();
        let checksums: Vec<(i64, Vec<u8>)> = sql::query_as(
            "SELECT version, checksum FROM _sqlx_migrations WHERE version <= 29 ORDER BY version",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(checksums, previous_checksums);
        let rows: Vec<(String, String, String)> =
            sql::query_as("SELECT Id, NormalizedUsername, Password FROM Users ORDER BY Id")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(
            rows,
            [
                ("a".into(), "MÜNCHEN".into(), "original-hash".into()),
                ("b".into(), "ı".into(), "original-hash".into())
            ]
        );
        let permissions: i64 =
            sql::query_scalar("SELECT COUNT(*) FROM Permissions WHERE UserId = 'a' AND Value = 1")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(permissions, 1);
        let applied: i64 = sql::query_scalar(
            "SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 30 AND success",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(applied, 1);
        db.close().await;
        let reopened = Database::connect_sized(&url, Some(1)).await.unwrap();
        reopened.run_migrations().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_a_jellyfin_database_with_an_unknown_migration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let mut ids = JELLYFIN_10_11_8_MIGRATIONS.to_vec();
        ids.push("20270101000000_SomethingFromTheFuture");
        seed_jellyfin_fixture(&path, &ids).await;

        let url = format!("sqlite://{}", path.display());
        let err = Database::connect_sized(&url, Some(2))
            .await
            .expect_err("adoption must refuse an unknown migration");
        assert!(
            matches!(err, crate::DbError::UnsupportedJellyfinDatabase { .. }),
            "unexpected error: {err}"
        );
        assert!(err.to_string().contains("SomethingFromTheFuture"));
        assert!(!path.with_extension("db.pre-ferrofin").exists());
    }

    /// 12.1 adds three code-migration ids and re-dates `MigrateRatingLevels`:
    /// an install upgraded 12.0 → 12.1 keeps the old id (105 ids), one that
    /// went 10.11 → 12.1 never had it (104). Both are the 12.1 generation; a
    /// 12.0 set with only some of the three is neither.
    #[rstest::rstest]
    #[case(true, 105)]
    #[case(false, 104)]
    #[tokio::test]
    async fn adopts_a_jellyfin_12_1_database_on_either_upgrade_route(
        #[case] upgraded_from_12_0: bool,
        #[case] expected_rows: usize,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let mut ids: Vec<&str> = JELLYFIN_12_0_MIGRATIONS
            .iter()
            .copied()
            .filter(|id| upgraded_from_12_0 || *id != RATING_LEVELS_12_0)
            .chain(JELLYFIN_12_1_ADDITIVE_MIGRATIONS)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids.len(), expected_rows);
        seed_jellyfin_fixture_with(&path, SCHEMA_12_0, &ids).await;

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("12.1 adoption succeeds");
        assert_eq!(
            db.adoption_state()
                .await
                .expect("state")
                .map(|s| s.generation),
            Some("12.1.0".to_owned())
        );
        let versions = recorded_versions(&db).await;
        assert!(
            versions.contains(&32),
            "0032 baselined: the shape is 12.0's"
        );
        assert!(
            versions.contains(&30),
            "0030 baselined: NormalizedUsername exists"
        );
        assert!(
            !path.with_extension("db.pre-0032").exists(),
            "no rebuild ran"
        );
    }

    #[tokio::test]
    async fn refuses_a_12_0_set_with_only_part_of_12_1() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        // Two of the three 12.1 ids: closer to 12.1 (one missing) than to
        // 12.0 (two unknown), and refused either way.
        let mut ids: Vec<&str> = JELLYFIN_12_0_MIGRATIONS.to_vec();
        ids.extend(&JELLYFIN_12_1_ADDITIVE_MIGRATIONS[..2]);
        ids.sort_unstable();
        seed_jellyfin_fixture_with(&path, SCHEMA_12_0, &ids).await;

        let url = format!("sqlite://{}", path.display());
        let err = Database::connect_sized(&url, Some(2))
            .await
            .expect_err("a partial 12.1 history is refused");
        let text = err.to_string();
        assert!(text.contains("closest is 12.1.0"), "{text}");
        assert!(
            text.contains("20260911120000_StripEmbeddedLinkedChildren"),
            "{text}"
        );
        assert!(!path.with_extension("db.pre-ferrofin").exists());
    }

    /// 12.2 records four new ids on top of 12.1's two surviving routines and
    /// re-dates `MigrateRatingLevels` again, so each upgrade route leaves a
    /// different count: 10.11 → 12.2 carries neither older rating id (107),
    /// 12.0 → 12.2 keeps `20260302…` (108), 12.1-from-10.11 → 12.2 keeps
    /// `20260910…` (108), and 12.1-from-12.0 → 12.2 keeps both (109). All four
    /// are the 12.2 generation, and `0040` is baselined: the database already has
    /// the partial `OwnerId` pair.
    ///
    /// Jellyfin 12.3 and 12.4 add no EF migration and no code routine (`v12.2`
    /// to `v12.4` changes no `Migrations/` file), so a database they upgrade
    /// keeps the set of the route it came by: 12.3 on the 12.1-from-12.0 → 12.2
    /// database and 12.4 on that 12.3 one keep 109 ids, and either release
    /// straight from 10.11 keeps 107, as the adoption fixtures record. Releases
    /// sharing a set share the logged generation, so each adopts as `12.2.0`.
    #[rstest::rstest]
    #[case::from_10_11(false, false, 107)]
    #[case::from_12_0(true, false, 108)]
    #[case::from_12_1_of_10_11(false, true, 108)]
    #[case::from_12_1_of_12_0(true, true, 109)]
    #[case::jellyfin_12_3_from_12_2(true, true, 109)]
    #[case::jellyfin_12_3_from_10_11(false, false, 107)]
    #[case::jellyfin_12_4_from_12_3(true, true, 109)]
    #[case::jellyfin_12_4_from_10_11(false, false, 107)]
    #[tokio::test]
    async fn adopts_a_jellyfin_12_2_database_on_every_upgrade_route(
        #[case] passed_through_12_0: bool,
        #[case] passed_through_12_1: bool,
        #[case] expected_rows: usize,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let mut ids: Vec<&str> = JELLYFIN_12_0_MIGRATIONS
            .iter()
            .copied()
            .filter(|id| passed_through_12_0 || *id != RATING_LEVELS_12_0)
            .chain(JELLYFIN_12_2_ADDITIVE_MIGRATIONS)
            .collect();
        if passed_through_12_1 {
            ids.push("20260910120000_MigrateRatingLevels");
        }
        ids.sort_unstable();
        assert_eq!(ids.len(), expected_rows);
        seed_jellyfin_fixture_with(&path, SCHEMA_12_2, &ids).await;

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("12.2 adoption succeeds");
        assert_eq!(
            db.adoption_state()
                .await
                .expect("state")
                .map(|s| s.generation),
            Some("12.2.0".to_owned())
        );
        let versions = recorded_versions(&db).await;
        for baselined in [30, 32, 40] {
            assert!(versions.contains(&baselined), "{baselined:04} recorded");
        }
        assert!(
            !path.with_extension("db.pre-0032").exists(),
            "no rebuild ran"
        );
        let owner_index: String = sql::query_scalar(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'IX_BaseItems_OwnerId'",
        )
        .fetch_one(db.pool())
        .await
        .expect("IX_BaseItems_OwnerId");
        assert!(
            owner_index.ends_with(r#"WHERE "OwnerId" IS NOT NULL"#),
            "{owner_index}"
        );
    }

    #[tokio::test]
    async fn refuses_a_12_1_set_with_only_part_of_12_2() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        // 12.1 (from 12.0) plus three of 12.2's four new ids: one id short of
        // 12.2, three unknown to 12.1. (Two of four would tie the two
        // generations, and a tie reports the older one.) Refused either way.
        let mut ids: Vec<&str> = JELLYFIN_12_0_MIGRATIONS.to_vec();
        ids.extend(JELLYFIN_12_1_ADDITIVE_MIGRATIONS);
        ids.extend(&JELLYFIN_12_2_ADDITIVE_MIGRATIONS[2..5]);
        ids.sort_unstable();
        seed_jellyfin_fixture_with(&path, SCHEMA_12_0, &ids).await;

        let url = format!("sqlite://{}", path.display());
        let err = Database::connect_sized(&url, Some(2))
            .await
            .expect_err("a partial 12.2 history is refused");
        let text = err.to_string();
        assert!(text.contains("closest is 12.2.0"), "{text}");
        assert!(
            text.contains("20261002210711_MakeOwnerIdIndexesPartial"),
            "{text}"
        );
        assert!(!path.with_extension("db.pre-ferrofin").exists());
    }

    /// The `__EFMigrationsHistory` of a fresh Jellyfin 12.0 install (100 ids):
    /// the portable `jellyfin_12.0-amd64` tarball booted once on empty directories
    /// (2026-10-12).
    const FRESH_12_0: [&str; 100] = [
        "20200514181226_AddActivityLog",
        "20200613202153_AddUsers",
        "20200728005145_AddDisplayPreferences",
        "20200905220533_FixDisplayPreferencesIndex",
        "20201004171403_AddMaxActiveSessions",
        "20201204223655_AddCustomDisplayPreferences",
        "20210320181425_AddIndexesAndCollations",
        "20210407110544_NullableCustomPrefValue",
        "20210814002109_AddDevices",
        "20221022080052_AddIndexActivityLogsDateCreated",
        "20230526173516_RemoveEasyPassword",
        "20230626233818_AddTrickplayInfos",
        "20230923170422_UserCastReceiver",
        "20240729140605_AddMediaSegments",
        "20240928082930_MarkSegmentProviderIdNonNullable",
        "20241020103111_LibraryDbMigration",
        "20241111131257_AddedCustomDataKey",
        "20241111135439_AddedCustomDataKeyKey",
        "20241112152323_FixAncestorIdConfig",
        "20241112232041_FixMediaStreams",
        "20241112234144_FixMediaStreams2",
        "20241113133548_EnforceUniqueItemValue",
        "20250202021306_FixedCollation",
        "20250204092455_MakeStartEndDateNullable",
        "20250214031148_ChannelIdGuid",
        "20250326065026_AddInheritedParentalRatingSubValue",
        "20250327101120_AddKeyframeData",
        "20250327171413_AddHdr10PlusFlag",
        "20250331182844_FixAttachmentMigration",
        "20250401142247_FixAncestors",
        "20250405075612_FixItemValuesIndices",
        "20250420000000_CreateNetworkConfiguration",
        "20250420010000_MigrateNetworkConfiguration",
        "20250420020000_MigrateMusicBrainzTimeout",
        "20250420030000_MigrateEncodingOptions",
        "20250420040000_RenameEnableGroupingIntoCollections",
        "20250420050000_DisableTranscodingThrottling",
        "20250420060000_CreateUserLoggingConfigFile",
        "20250420070000_MigrateActivityLogDb",
        "20250420080000_RemoveDuplicateExtras",
        "20250420090000_AddDefaultPluginRepository",
        "20250420100000_MigrateUserDb",
        "20250420110000_ReaddDefaultPluginRepository",
        "20250420120000_MigrateDisplayPreferencesDb",
        "20250420130000_RemoveDownloadImagesInAdvance",
        "20250420140000_MigrateAuthenticationDb",
        "20250420150000_FixPlaylistOwner",
        "20250420160000_AddDefaultCastReceivers",
        "20250420170000_UpdateDefaultPluginRepository",
        "20250420180000_FixAudioData",
        "20250420193000_MigrateLibraryDbCompatibilityCheck",
        "20250420200000_MigrateLibraryDb",
        "20250420210000_MoveExtractedFiles",
        "20250420230000_MoveTrickplayFiles",
        "20250420230000_RefreshInternalDateModified",
        "20250421000000_MigrateKeyframeData",
        "20250609115616_DetachUserDataInsteadOfDelete",
        "20250618010000_MigrateLibraryUserData",
        "20250620180000_FixDates",
        "20250622170802_BaseItemImageInfoDateModifiedNullable",
        "20250714044826_ResetJournalMode",
        "20250730215000_ReseedFolderFlag",
        "20250913211637_AddProperParentChildRelationBaseItemWithCascade",
        "20250925203415_ExtendPeopleMapKey",
        "20251009200000_CleanMusicArtist",
        "20260113102337_AddLinkedChildrenTable",
        "20260113120000_MigrateLinkedChildren",
        "20260113203012_ChangeOwnerIdToGuid",
        "20260113230000_CleanupOrphanedExtras",
        "20260113233000_AddForeignKeyToOwnerId",
        "20260113233500_DropExtraIdsColumn",
        "20260115120000_FixIncorrectOwnerIdRelationships",
        "20260116114245_AddLatestItemsDateCreatedIndexes",
        "20260118182305_AddIndicesToImageInfo",
        "20260130232147_AddBaseItemNameIndex",
        "20260206200000_FixLibrarySubtitleDownloadLanguages",
        "20260206224832_IndexOptimizations",
        "20260215201634_ChangePrimaryVersionIdToGuid",
        "20260302090000_MigrateRatingLevels",
        "20260308123920_AddTypeCleanNameIndex",
        "20260504075755_AddPartialIndexForItemCounts",
        "20260508120000_MergeDuplicateMusicArtists",
        "20260508130000_MergeDuplicatePeople",
        "20260522092303_AddNormalizedUsername",
        "20260522092304_UpdateNormalizedUsername",
        "20260524120336_AddUniqueNormalizedUsernameIndex",
        "20260525010000_CleanupOrphanedExternalData",
        "20260531160000_DisableLegacyAuthorization",
        "20260610120000_RefreshCleanNamesAndValues",
        "20260722120000_RefreshForcedSortNames",
        "20260723111547_AllowDuplicatePlaylistChildren",
        "20260724185102_AddPrimaryVersionIdIndex",
        "20260728170000_AddPeopleNameLowerIndex",
        "20260728182152_AddPeopleItemMapCoveringIndex",
        "20260729120000_RestorePlaylistChildrenFromMetadata",
        "20260812050902_AddMediaStreamFilterIndex",
        "20260815063607_RemoveOrphanedUserPermissionsAndPreferences",
        "20260821120000_RecomputeSeriesPresentationKey",
        "20260825200000_ConsolidateLocalizedUserViews",
        "20260831100000_EnableLocalSimilarityProviders",
    ];

    /// The `__EFMigrationsHistory` of a fresh Jellyfin 12.1 install (102 ids):
    /// the portable `jellyfin_12.1-amd64` tarball booted once on empty directories
    /// (2026-10-12).
    const FRESH_12_1: [&str; 102] = [
        "20200514181226_AddActivityLog",
        "20200613202153_AddUsers",
        "20200728005145_AddDisplayPreferences",
        "20200905220533_FixDisplayPreferencesIndex",
        "20201004171403_AddMaxActiveSessions",
        "20201204223655_AddCustomDisplayPreferences",
        "20210320181425_AddIndexesAndCollations",
        "20210407110544_NullableCustomPrefValue",
        "20210814002109_AddDevices",
        "20221022080052_AddIndexActivityLogsDateCreated",
        "20230526173516_RemoveEasyPassword",
        "20230626233818_AddTrickplayInfos",
        "20230923170422_UserCastReceiver",
        "20240729140605_AddMediaSegments",
        "20240928082930_MarkSegmentProviderIdNonNullable",
        "20241020103111_LibraryDbMigration",
        "20241111131257_AddedCustomDataKey",
        "20241111135439_AddedCustomDataKeyKey",
        "20241112152323_FixAncestorIdConfig",
        "20241112232041_FixMediaStreams",
        "20241112234144_FixMediaStreams2",
        "20241113133548_EnforceUniqueItemValue",
        "20250202021306_FixedCollation",
        "20250204092455_MakeStartEndDateNullable",
        "20250214031148_ChannelIdGuid",
        "20250326065026_AddInheritedParentalRatingSubValue",
        "20250327101120_AddKeyframeData",
        "20250327171413_AddHdr10PlusFlag",
        "20250331182844_FixAttachmentMigration",
        "20250401142247_FixAncestors",
        "20250405075612_FixItemValuesIndices",
        "20250420000000_CreateNetworkConfiguration",
        "20250420010000_MigrateNetworkConfiguration",
        "20250420020000_MigrateMusicBrainzTimeout",
        "20250420030000_MigrateEncodingOptions",
        "20250420040000_RenameEnableGroupingIntoCollections",
        "20250420050000_DisableTranscodingThrottling",
        "20250420060000_CreateUserLoggingConfigFile",
        "20250420070000_MigrateActivityLogDb",
        "20250420080000_RemoveDuplicateExtras",
        "20250420090000_AddDefaultPluginRepository",
        "20250420100000_MigrateUserDb",
        "20250420110000_ReaddDefaultPluginRepository",
        "20250420120000_MigrateDisplayPreferencesDb",
        "20250420130000_RemoveDownloadImagesInAdvance",
        "20250420140000_MigrateAuthenticationDb",
        "20250420150000_FixPlaylistOwner",
        "20250420160000_AddDefaultCastReceivers",
        "20250420170000_UpdateDefaultPluginRepository",
        "20250420180000_FixAudioData",
        "20250420193000_MigrateLibraryDbCompatibilityCheck",
        "20250420200000_MigrateLibraryDb",
        "20250420210000_MoveExtractedFiles",
        "20250420230000_MoveTrickplayFiles",
        "20250420230000_RefreshInternalDateModified",
        "20250421000000_MigrateKeyframeData",
        "20250609115616_DetachUserDataInsteadOfDelete",
        "20250618010000_MigrateLibraryUserData",
        "20250620180000_FixDates",
        "20250622170802_BaseItemImageInfoDateModifiedNullable",
        "20250714044826_ResetJournalMode",
        "20250730215000_ReseedFolderFlag",
        "20250913211637_AddProperParentChildRelationBaseItemWithCascade",
        "20250925203415_ExtendPeopleMapKey",
        "20251009200000_CleanMusicArtist",
        "20260113102337_AddLinkedChildrenTable",
        "20260113120000_MigrateLinkedChildren",
        "20260113203012_ChangeOwnerIdToGuid",
        "20260113230000_CleanupOrphanedExtras",
        "20260113233000_AddForeignKeyToOwnerId",
        "20260113233500_DropExtraIdsColumn",
        "20260115120000_FixIncorrectOwnerIdRelationships",
        "20260116114245_AddLatestItemsDateCreatedIndexes",
        "20260118182305_AddIndicesToImageInfo",
        "20260130232147_AddBaseItemNameIndex",
        "20260206200000_FixLibrarySubtitleDownloadLanguages",
        "20260206224832_IndexOptimizations",
        "20260215201634_ChangePrimaryVersionIdToGuid",
        "20260308123920_AddTypeCleanNameIndex",
        "20260504075755_AddPartialIndexForItemCounts",
        "20260508120000_MergeDuplicateMusicArtists",
        "20260508130000_MergeDuplicatePeople",
        "20260522092303_AddNormalizedUsername",
        "20260522092304_UpdateNormalizedUsername",
        "20260524120336_AddUniqueNormalizedUsernameIndex",
        "20260525010000_CleanupOrphanedExternalData",
        "20260531160000_DisableLegacyAuthorization",
        "20260610120000_RefreshCleanNamesAndValues",
        "20260722120000_RefreshForcedSortNames",
        "20260723111547_AllowDuplicatePlaylistChildren",
        "20260724185102_AddPrimaryVersionIdIndex",
        "20260728170000_AddPeopleNameLowerIndex",
        "20260728182152_AddPeopleItemMapCoveringIndex",
        "20260729120000_RestorePlaylistChildrenFromMetadata",
        "20260812050902_AddMediaStreamFilterIndex",
        "20260815063607_RemoveOrphanedUserPermissionsAndPreferences",
        "20260821120000_RecomputeSeriesPresentationKey",
        "20260825200000_ConsolidateLocalizedUserViews",
        "20260831100000_EnableLocalSimilarityProviders",
        "20260908120000_RepairAlternateVersionLinks",
        "20260910120000_MigrateRatingLevels",
        "20260911120000_StripEmbeddedLinkedChildren",
    ];

    /// The `__EFMigrationsHistory` of a fresh Jellyfin 12.2 install (105 ids):
    /// the portable `jellyfin_12.2-amd64` tarball booted once on empty directories
    /// (2026-10-12).
    const FRESH_12_2: [&str; 105] = [
        "20200514181226_AddActivityLog",
        "20200613202153_AddUsers",
        "20200728005145_AddDisplayPreferences",
        "20200905220533_FixDisplayPreferencesIndex",
        "20201004171403_AddMaxActiveSessions",
        "20201204223655_AddCustomDisplayPreferences",
        "20210320181425_AddIndexesAndCollations",
        "20210407110544_NullableCustomPrefValue",
        "20210814002109_AddDevices",
        "20221022080052_AddIndexActivityLogsDateCreated",
        "20230526173516_RemoveEasyPassword",
        "20230626233818_AddTrickplayInfos",
        "20230923170422_UserCastReceiver",
        "20240729140605_AddMediaSegments",
        "20240928082930_MarkSegmentProviderIdNonNullable",
        "20241020103111_LibraryDbMigration",
        "20241111131257_AddedCustomDataKey",
        "20241111135439_AddedCustomDataKeyKey",
        "20241112152323_FixAncestorIdConfig",
        "20241112232041_FixMediaStreams",
        "20241112234144_FixMediaStreams2",
        "20241113133548_EnforceUniqueItemValue",
        "20250202021306_FixedCollation",
        "20250204092455_MakeStartEndDateNullable",
        "20250214031148_ChannelIdGuid",
        "20250326065026_AddInheritedParentalRatingSubValue",
        "20250327101120_AddKeyframeData",
        "20250327171413_AddHdr10PlusFlag",
        "20250331182844_FixAttachmentMigration",
        "20250401142247_FixAncestors",
        "20250405075612_FixItemValuesIndices",
        "20250420000000_CreateNetworkConfiguration",
        "20250420010000_MigrateNetworkConfiguration",
        "20250420020000_MigrateMusicBrainzTimeout",
        "20250420030000_MigrateEncodingOptions",
        "20250420040000_RenameEnableGroupingIntoCollections",
        "20250420050000_DisableTranscodingThrottling",
        "20250420060000_CreateUserLoggingConfigFile",
        "20250420070000_MigrateActivityLogDb",
        "20250420080000_RemoveDuplicateExtras",
        "20250420090000_AddDefaultPluginRepository",
        "20250420100000_MigrateUserDb",
        "20250420110000_ReaddDefaultPluginRepository",
        "20250420120000_MigrateDisplayPreferencesDb",
        "20250420130000_RemoveDownloadImagesInAdvance",
        "20250420140000_MigrateAuthenticationDb",
        "20250420150000_FixPlaylistOwner",
        "20250420160000_AddDefaultCastReceivers",
        "20250420170000_UpdateDefaultPluginRepository",
        "20250420180000_FixAudioData",
        "20250420193000_MigrateLibraryDbCompatibilityCheck",
        "20250420200000_MigrateLibraryDb",
        "20250420210000_MoveExtractedFiles",
        "20250420230000_MoveTrickplayFiles",
        "20250420230000_RefreshInternalDateModified",
        "20250421000000_MigrateKeyframeData",
        "20250609115616_DetachUserDataInsteadOfDelete",
        "20250618010000_MigrateLibraryUserData",
        "20250620180000_FixDates",
        "20250622170802_BaseItemImageInfoDateModifiedNullable",
        "20250714044826_ResetJournalMode",
        "20250730215000_ReseedFolderFlag",
        "20250913211637_AddProperParentChildRelationBaseItemWithCascade",
        "20250925203415_ExtendPeopleMapKey",
        "20251009200000_CleanMusicArtist",
        "20260113102337_AddLinkedChildrenTable",
        "20260113120000_MigrateLinkedChildren",
        "20260113203012_ChangeOwnerIdToGuid",
        "20260113230000_CleanupOrphanedExtras",
        "20260113233000_AddForeignKeyToOwnerId",
        "20260113233500_DropExtraIdsColumn",
        "20260115120000_FixIncorrectOwnerIdRelationships",
        "20260116114245_AddLatestItemsDateCreatedIndexes",
        "20260118182305_AddIndicesToImageInfo",
        "20260130232147_AddBaseItemNameIndex",
        "20260206200000_FixLibrarySubtitleDownloadLanguages",
        "20260206224832_IndexOptimizations",
        "20260215201634_ChangePrimaryVersionIdToGuid",
        "20260308123920_AddTypeCleanNameIndex",
        "20260504075755_AddPartialIndexForItemCounts",
        "20260508120000_MergeDuplicateMusicArtists",
        "20260508130000_MergeDuplicatePeople",
        "20260522092303_AddNormalizedUsername",
        "20260522092304_UpdateNormalizedUsername",
        "20260524120336_AddUniqueNormalizedUsernameIndex",
        "20260525010000_CleanupOrphanedExternalData",
        "20260531160000_DisableLegacyAuthorization",
        "20260610120000_RefreshCleanNamesAndValues",
        "20260722120000_RefreshForcedSortNames",
        "20260723111547_AllowDuplicatePlaylistChildren",
        "20260724185102_AddPrimaryVersionIdIndex",
        "20260728170000_AddPeopleNameLowerIndex",
        "20260728182152_AddPeopleItemMapCoveringIndex",
        "20260729120000_RestorePlaylistChildrenFromMetadata",
        "20260812050902_AddMediaStreamFilterIndex",
        "20260815063607_RemoveOrphanedUserPermissionsAndPreferences",
        "20260821120000_RecomputeSeriesPresentationKey",
        "20260825200000_ConsolidateLocalizedUserViews",
        "20260831100000_EnableLocalSimilarityProviders",
        "20260908120000_RepairAlternateVersionLinks",
        "20260911120000_StripEmbeddedLinkedChildren",
        "20260912120000_HarmonizeConflictingUserData",
        "20260915104305_FixNullEncoderPreset",
        "20260915120000_MigrateRatingLevels",
        "20261002210711_MakeOwnerIdIndexesPartial",
    ];

    /// The one statement a fresh 12.x install lacks next to the schema pins.
    const CUSTOM_PREFS_USER_INDEX: &str = "CREATE INDEX \"IX_CustomItemDisplayPreferences_UserId\" \
         ON \"CustomItemDisplayPreferences\"(\n  \"UserId\"\n);";

    /// `schema` in the shape a fresh Jellyfin install has: without
    /// `IX_CustomItemDisplayPreferences_UserId`, which
    /// `20210320181425_AddIndexesAndCollations` drops.
    fn fresh_install_schema(schema: &str) -> String {
        assert!(
            schema.contains(CUSTOM_PREFS_USER_INDEX),
            "the pin carries the index"
        );
        schema.replace(CUSTOM_PREFS_USER_INDEX, "")
    }

    /// A fresh 12.x install records only the routines its code base still has, so
    /// it lacks the retired 10.11-era ids every upgraded database carries, and its
    /// schema lacks `IX_CustomItemDisplayPreferences_UserId`. It is still its own
    /// generation, and `0041` gives it the index. A fresh 12.3 or 12.4 install
    /// records 12.2's fresh set and schema (neither release adds a migration), so
    /// it adopts as `12.2.0`.
    #[rstest::rstest]
    #[case::fresh_12_0("12.0.0", SCHEMA_12_0, &FRESH_12_0)]
    #[case::fresh_12_1("12.1.0", SCHEMA_12_0, &FRESH_12_1)]
    #[case::fresh_12_2("12.2.0", SCHEMA_12_2, &FRESH_12_2)]
    #[case::fresh_12_3("12.2.0", SCHEMA_12_2, &FRESH_12_2)]
    #[case::fresh_12_4("12.2.0", SCHEMA_12_2, &FRESH_12_2)]
    #[tokio::test]
    async fn adopts_a_fresh_jellyfin_12_x_install(
        #[case] generation: &str,
        #[case] schema: &str,
        #[case] ids: &[&str],
    ) {
        // The captured truth is exactly the generation's required set.
        let expected = JELLYFIN_GENERATIONS
            .iter()
            .find(|g| g.name == generation)
            .expect("generation")
            .ids();
        assert_eq!(
            ids,
            expected.as_slice(),
            "{generation}: fresh set = required set"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture_with(&path, &fresh_install_schema(schema), ids).await;

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("fresh-install adoption succeeds");
        assert_eq!(
            db.adoption_state()
                .await
                .expect("state")
                .map(|s| s.generation),
            Some(generation.to_owned())
        );
        assert!(
            recorded_versions(&db).await.contains(&41),
            "0041 ran (it is never baselined)"
        );
        let index: String = sql::query_scalar(
            "SELECT sql FROM sqlite_master WHERE type = 'index' \
             AND name = 'IX_CustomItemDisplayPreferences_UserId'",
        )
        .fetch_one(db.pool())
        .await
        .expect("0041 created IX_CustomItemDisplayPreferences_UserId");
        assert_eq!(
            format!("{index};"),
            CUSTOM_PREFS_USER_INDEX,
            "byte-identical to the schema pin"
        );
    }

    /// Every id set a generation accepts — its required set plus any subset of its
    /// optional ids — matches that generation and no other, so a 12.0-fresh set can
    /// never adopt as 12.1, nor a 12.1 one as 12.2.
    #[test]
    fn no_id_set_matches_two_generations() {
        for owner in &JELLYFIN_GENERATIONS {
            let optional: Vec<&str> = owner.optional_ids.to_vec();
            for mask in 0..1_u32 << optional.len() {
                let mut applied: Vec<String> = owner.ids().into_iter().map(str::to_owned).collect();
                applied.extend(
                    optional
                        .iter()
                        .enumerate()
                        .filter(|(bit, _)| mask & (1 << bit) != 0)
                        .map(|(_, id)| (*id).to_owned()),
                );
                applied.sort_unstable();
                for other in &JELLYFIN_GENERATIONS {
                    assert_eq!(
                        other.matches(&applied),
                        other.name == owner.name,
                        "{} set (optional mask {mask:#b}) vs {}",
                        owner.name,
                        other.name
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn adopts_a_jellyfin_12_0_database_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture_with(&path, SCHEMA_12_0, &JELLYFIN_12_0_MIGRATIONS).await;
        // What a Jellyfin 12 database always carries and Ferrofin never keeps.
        {
            use sqlx::ConnectOptions;
            let mut conn = SqliteConnectOptions::new()
                .filename(&path)
                .connect()
                .await
                .expect("open");
            sqlx::query("ANALYZE")
                .execute(&mut conn)
                .await
                .expect("analyze");
            sqlx::Connection::close(conn).await.expect("close");
        }

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("adoption succeeds");

        let versions = recorded_versions(&db).await;
        assert_eq!(versions, chain_versions());
        assert!(versions.contains(&32), "0032 baselined");
        assert!(versions.contains(&33), "0033 executed");
        // 0032 was baselined, never run: no rebuild happened, no snapshot.
        assert!(!path.with_extension("db.pre-0032").exists());
        assert!(path.with_extension("db.pre-ferrofin").exists());
        assert_eq!(
            db.adoption_state().await.expect("adoption state"),
            Some(AdoptionState {
                generation: "12.0.0".into(),
                membership_import_done: false
            })
        );
        // 0033's hygiene ran on this path too, and the boot drops stat4.
        assert!(!table_exists(&db, "sqlite_stat1").await);
        assert!(!table_exists(&db, "sqlite_stat4").await);
        let ef_rows: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "__EFMigrationsHistory""#)
            .fetch_one(db.pool())
            .await
            .expect("ef rows");
        assert_eq!(ef_rows, 102);
        // The 12.0 fixture and the converged chain must agree on the shape —
        // the conformance test proves it for a fresh database, this proves the
        // adopted one still passes the same schema-level integrity check.
        let violations = sql::query("PRAGMA foreign_key_check")
            .fetch_all(db.pool())
            .await
            .expect("fk check");
        assert!(violations.is_empty());

        drop(db);
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("re-open after adoption");
        assert_eq!(recorded_versions(&db).await.len(), versions.len());
    }

    #[tokio::test]
    async fn refuses_a_12_0_database_missing_one_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        let short = &JELLYFIN_12_0_MIGRATIONS[..JELLYFIN_12_0_MIGRATIONS.len() - 1];
        seed_jellyfin_fixture_with(&path, SCHEMA_12_0, short).await;

        let url = format!("sqlite://{}", path.display());
        let err = Database::connect_sized(&url, Some(2))
            .await
            .expect_err("adoption must refuse");
        let message = err.to_string();
        assert!(
            matches!(err, crate::DbError::UnsupportedJellyfinDatabase { .. }),
            "unexpected error: {err}"
        );
        assert!(message.contains("closest is 12.0.0"), "{message}");
        assert!(
            message.contains("EnableLocalSimilarityProviders"),
            "{message}"
        );
        assert!(!path.with_extension("db.pre-ferrofin").exists());
    }

    #[tokio::test]
    async fn refuses_a_database_between_generations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        // 10.11.8 plus five of 12.0's ids: a half-upgraded database.
        let mut ids: Vec<&str> = JELLYFIN_10_11_8_MIGRATIONS.to_vec();
        ids.extend(
            JELLYFIN_12_0_MIGRATIONS
                .iter()
                .filter(|id| !JELLYFIN_10_11_8_MIGRATIONS.contains(id))
                .take(5),
        );
        seed_jellyfin_fixture(&path, &ids).await;

        let url = format!("sqlite://{}", path.display());
        let err = Database::connect_sized(&url, Some(2))
            .await
            .expect_err("adoption must refuse");
        assert!(err.to_string().contains("closest is 10.11.8"), "{err}");
        assert!(!table_exists_at(&path, "_sqlx_migrations").await);
        assert!(!table_exists_at(&path, "FerrofinAdoption").await);
    }

    async fn table_exists_at(path: &std::path::Path, name: &str) -> bool {
        use sqlx::ConnectOptions;
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .connect()
            .await
            .expect("open");
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        )
        .bind(name)
        .fetch_one(&mut conn)
        .await
        .expect("sqlite_master");
        sqlx::Connection::close(conn).await.expect("close");
        n > 0
    }

    /// A crash after the baseline transaction committed but before
    /// `MIGRATOR.run`: the next boot must skip the gate (history exists), run
    /// the chain, and still know the generation from the adoption record.
    #[tokio::test]
    async fn adoption_survives_a_crash_between_baseline_and_migrations() {
        use sqlx::ConnectOptions;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture(&path, &JELLYFIN_10_11_8_MIGRATIONS).await;
        // Replay exactly what the adoption transaction writes, then "crash".
        let mut conn = SqliteConnectOptions::new()
            .filename(&path)
            .connect()
            .await
            .expect("open");
        {
            use sqlx::migrate::Migrate;
            conn.ensure_migrations_table(&MIGRATOR.table_name)
                .await
                .expect("history table");
        }
        for migration in MIGRATOR.iter().filter(|m| m.version <= 7) {
            sqlx::query(
                "INSERT INTO _sqlx_migrations \
                 (version, description, installed_on, success, checksum, execution_time) \
                 VALUES (?1, ?2, CURRENT_TIMESTAMP, TRUE, ?3, 0)",
            )
            .bind(migration.version)
            .bind(&*migration.description)
            .bind(&*migration.checksum)
            .execute(&mut conn)
            .await
            .expect("baseline row");
        }
        sqlx::query(ADOPTION_TABLE_DDL)
            .execute(&mut conn)
            .await
            .expect("adoption table");
        sqlx::query(
            r#"INSERT INTO "FerrofinAdoption" ("Generation", "AdoptedAt", "MembershipImportDone")
               VALUES ('10.11.8', CURRENT_TIMESTAMP, 0)"#,
        )
        .execute(&mut conn)
        .await
        .expect("adoption row");
        sqlx::Connection::close(conn).await.expect("close");

        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("boot after the crash completes the chain");
        assert_eq!(recorded_versions(&db).await, chain_versions());
        // No second adoption happened: no safety copy was taken by the gate.
        assert!(!path.with_extension("db.pre-ferrofin").exists());
        assert_eq!(
            db.adoption_state()
                .await
                .expect("state")
                .map(|s| s.generation),
            Some("10.11.8".into())
        );
    }

    /// An install adopted before the adoption record existed (or a
    /// Ferrofin-native database) has no record: repairs keyed on it never run.
    #[tokio::test]
    async fn a_database_without_an_adoption_record_reports_none() {
        let db = Database::connect_in_memory().await.expect("connect");
        db.run_migrations().await.expect("migrate");
        assert_eq!(db.adoption_state().await.expect("state"), None);
    }

    #[tokio::test]
    async fn refuses_a_wrong_generation_jellyfin_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        // One migration short of the 10.11.8 set — e.g. an older 10.11.x or a
        // partially upgraded database.
        let short = &JELLYFIN_10_11_8_MIGRATIONS[..JELLYFIN_10_11_8_MIGRATIONS.len() - 1];
        seed_jellyfin_fixture(&path, short).await;

        let url = format!("sqlite://{}", path.display());
        let err = Database::connect_sized(&url, Some(2))
            .await
            .expect_err("adoption must refuse");
        assert!(
            matches!(err, crate::DbError::UnsupportedJellyfinDatabase { .. }),
            "unexpected error: {err}"
        );
        // Refusal leaves the database untouched: no sqlx history, no backup.
        assert!(!path.with_extension("db.pre-ferrofin").exists());
    }

    /// Counts foreign keys whose target table does not exist. 0009 shipped FK
    /// targets under their pre-0007 names, which dangled on every adopted
    /// database (fresh ones were rescued by 0007's rename rewriting the real
    /// tables' FK texts) — the first Live TV channel INSERT then failed with
    /// `no such table: main.LiveTvTunerHosts`. 0029 rebuilds the targets.
    async fn dangling_fk_count(pool: &Pool) -> i64 {
        sql::query_scalar(
            r#"SELECT count(*) FROM sqlite_master m, pragma_foreign_key_list(m.name) f
               WHERE m.type = 'table'
                 AND f."table" NOT IN (SELECT name FROM sqlite_master WHERE type = 'table')"#,
        )
        .fetch_one(pool)
        .await
        .expect("dangling fk audit")
    }

    #[tokio::test]
    async fn adopted_database_accepts_live_tv_writes() {
        // Found live by the parity suite on the pinned real snapshot: guide
        // refresh died on the dangling channel→tuner FK. The write path below
        // runs with foreign_keys=ON (the normal runtime pool), so it fails
        // loudly if any Live TV FK target regresses to a name that is not there.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("jellyfin.db");
        seed_jellyfin_fixture(&path, &JELLYFIN_10_11_8_MIGRATIONS).await;
        let url = format!("sqlite://{}", path.display());
        let db = Database::connect_sized(&url, Some(2))
            .await
            .expect("adoption succeeds");

        assert_eq!(
            dangling_fk_count(db.pool()).await,
            0,
            "no FK may dangle after adoption"
        );

        sql::query(
            r#"INSERT INTO "FerrofinLiveTvTunerHosts" ("Id","Url","Type","Data")
               VALUES ('t-fk','http://x','m3u','{}')"#,
        )
        .execute(db.pool())
        .await
        .expect("tuner insert");
        sql::query(
            r#"INSERT INTO "FerrofinLiveTvChannels" ("Id","TunerHostId","Name","StreamUrl")
               VALUES ('c-fk','t-fk','Ch','http://s')"#,
        )
        .execute(db.pool())
        .await
        .expect("channel insert under FK enforcement");
        sql::query(
            r#"INSERT INTO "FerrofinLiveTvPrograms" ("Id","ChannelId","StartDate","Title")
               VALUES ('p-fk','c-fk','2026-01-01T00:00:00Z','Prog')"#,
        )
        .execute(db.pool())
        .await
        .expect("program insert under FK enforcement");
        // Deleting the tuner leaves its channel for the guide refresh to prune
        // (0046), and the programme key cascades through the CORRECT target:
        // deleting the channel clears its programme.
        sql::query(r#"DELETE FROM "FerrofinLiveTvTunerHosts" WHERE "Id" = 't-fk'"#)
            .execute(db.pool())
            .await
            .expect("tuner delete");
        let left: i64 = sql::query_scalar(
            r#"SELECT (SELECT count(*) FROM "FerrofinLiveTvChannels" WHERE "Id"='c-fk')
                    + (SELECT count(*) FROM "FerrofinLiveTvPrograms" WHERE "Id"='p-fk')"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("tuner delete audit");
        assert_eq!(left, 2, "a tuner's delete leaves its channel and programme");
        sql::query(r#"DELETE FROM "FerrofinLiveTvChannels" WHERE "Id" = 'c-fk'"#)
            .execute(db.pool())
            .await
            .expect("channel delete");
        let left: i64 =
            sql::query_scalar(r#"SELECT count(*) FROM "FerrofinLiveTvPrograms" WHERE "Id"='p-fk'"#)
                .fetch_one(db.pool())
                .await
                .expect("cascade audit");
        assert_eq!(left, 0, "delete must cascade channel → programme");
    }

    #[tokio::test]
    async fn fresh_database_has_no_dangling_foreign_keys() {
        // connect_in_memory + run_migrations, NOT connect("sqlite::memory:"):
        // the latter skips the migration block for in-memory URLs and would
        // audit an empty schema — a vacuous pass. The table-count assertion
        // keeps this test from ever going quietly vacuous again.
        let db = Database::connect_in_memory()
            .await
            .expect("in-memory connect");
        db.run_migrations().await.expect("migrations apply");
        let tables: i64 =
            sql::query_scalar("SELECT count(*) FROM sqlite_master WHERE type = 'table'")
                .fetch_one(db.pool())
                .await
                .expect("table count");
        assert!(
            tables > 20,
            "audit must run against the migrated schema, not an empty db"
        );
        assert_eq!(dangling_fk_count(db.pool()).await, 0);
    }

    #[tokio::test]
    async fn connect_file_roundtrips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ferrofin-test.db");
        let url = format!("sqlite://{}", path.display());

        let db = Database::connect(&url).await.expect("file connect");
        db.run_migrations().await.expect("migrations apply");

        let count: i64 = sql::query_scalar("SELECT COUNT(*) FROM \"Users\"")
            .fetch_one(db.pool())
            .await
            .expect("query Users");
        assert_eq!(count, 0);
    }
}
