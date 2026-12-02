//! Backend boundary for [`Database`](crate::Database).
//!
//! Ferrofin currently runs on SQLite only. This module names the backend and
//! SQL-dialect seam so a future backend can be added without renaming today's
//! SQLite-only API. It changes no behavior; [`Database::backend`] always
//! reports [`DatabaseBackend::Sqlite`], [`Database::dialect`] always reports
//! [`DbDialect::Sqlite`], and [`Database::is_sqlite`] is always `true`.
//!
//! # SQLite-only knobs used today
//!
//! Everything below is SQLite-specific and is not portable to another backend.
//! It is documented here only; this module does not wrap, rename, or change
//! any of it.
//!
//! - `sqlx::sqlite::SqliteConnectOptions` (`SqliteConnectOptions`), with
//!   `create_if_missing(true)`, `journal_mode=WAL`
//!   (`sqlx::sqlite::SqliteJournalMode::Wal`), `synchronous=NORMAL`
//!   (`sqlx::sqlite::SqliteSynchronous::Normal`), `busy_timeout=30s`,
//!   `PRAGMA mmap_size`, `PRAGMA foreign_keys`, `statement_cache_capacity`,
//!   `foreign_keys=OFF` on the migration connection, `.begin_with(...)`, and
//!   `sqlx::SqlitePool` / `sqlx::SqlitePoolOptions` (`SqlitePool`).
//! - `PRAGMA foreign_key_check`, `PRAGMA integrity_check`,
//!   `PRAGMA table_info`, `PRAGMA index_list`, `PRAGMA index_info`,
//!   `PRAGMA wal_checkpoint`, `PRAGMA wal_checkpoint(PASSIVE)`,
//!   `PRAGMA wal_checkpoint(TRUNCATE)`, `PRAGMA wal_autocheckpoint`,
//!   `PRAGMA optimize`.
//! - `VACUUM`, `VACUUM INTO`.
//! - `sqlite_master`, `temp.sqlite_master`, `_sqlx_migrations`,
//!   `__EFMigrationsHistory`, `__EFMigrationsLock`, `sqlite_stat1`
//!   (and `sqlite_stat4`), `sqlite_sequence`, `AUTOINCREMENT`.
//! - `INSERT OR`, `INSERT OR IGNORE`, `INSERT OR REPLACE`, `COLLATE NOCASE`,
//!   `strftime`, SQLite `PRAGMA`, `BEGIN IMMEDIATE`.
//! - Custom `ferrofin_*` SQL functions (`ferrofin_random`, `ferrofin_*`).
//!
//! `ON CONFLICT`, `ON CONFLICT ... DO UPDATE`, `RETURNING`, `CURRENT_TIMESTAMP`
//! and parts of `COLLATE` are used today, but are not unique to SQLite; this
//! boundary does not claim they are.
//! - Ferrofin-own `Ferrofin*` tables and `FerrofinIX_*` indexes in a
//!   collision-proof namespace; Jellyfin's schema stays pinned byte-equal to
//!   Jellyfin 12.0.
//! - `adopt_jellyfin_database`, `JELLYFIN_GENERATIONS`, `match_generation`,
//!   `jellyfin.db.pre-ferrofin`, `jellyfin.db.pre-*`, `.pre-NNNN`, `.partial`.
//! - `snapshotter`, `checkpointer`, `wal_checkpoints`, `truncate_wal`,
//!   `snapshot_to`, `snapshot_once`.
//! - `export-jellyfin`, `roundtrip`.
//!
//! No ORM is used; queries remain runtime sqlx, no compile-time `query!`.
//! No Postgres support is added in this module.

use std::fmt;

/// The persistence backend behind [`Database`](crate::Database).
///
/// `Postgres` is not accepted yet: there is no `Postgres` variant, no
/// connection wiring, no schema or parity claim, and no behavior change. The
/// name `Postgres` is reserved for a future backend but not wired. This enum
/// is a boundary for a future Postgres backend (PR 2); today
/// [`DatabaseBackend::Sqlite`] is the only backend and
/// [`Database::backend`](crate::Database::backend) returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DatabaseBackend {
    /// SQLite via sqlx runtime queries. The only backend.
    Sqlite,
}

impl DatabaseBackend {
    /// Canonical short name: `sqlite`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
        }
    }
}

impl fmt::Display for DatabaseBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The SQL dialect emitted for a [`DatabaseBackend`].
///
/// Only [`DbDialect::Sqlite`] exists. `Postgres` is not accepted yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbDialect {
    /// SQLite dialect. The only dialect.
    Sqlite,
}

impl DbDialect {
    /// The backend this dialect belongs to.
    #[must_use]
    pub const fn backend(self) -> DatabaseBackend {
        match self {
            Self::Sqlite => DatabaseBackend::Sqlite,
        }
    }

    /// Whether this dialect is SQLite. Always `true` today.
    #[must_use]
    pub const fn is_sqlite(self) -> bool {
        match self {
            Self::Sqlite => true,
        }
    }
}

impl crate::Database {
    /// The persistence backend. Always [`DatabaseBackend::Sqlite`].
    #[must_use]
    pub fn backend(&self) -> DatabaseBackend {
        DatabaseBackend::Sqlite
    }

    /// The SQL dialect. Always [`DbDialect::Sqlite`].
    #[must_use]
    pub fn dialect(&self) -> DbDialect {
        DbDialect::Sqlite
    }

    /// Whether the backend is SQLite. Always `true` today.
    #[must_use]
    pub fn is_sqlite(&self) -> bool {
        self.dialect().is_sqlite()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_is_the_only_backend() {
        assert_eq!(DatabaseBackend::Sqlite.as_str(), "sqlite");
        assert_eq!(DatabaseBackend::Sqlite.to_string(), "sqlite");
    }

    #[test]
    fn dialect_returns_sqlite() {
        assert_eq!(DbDialect::Sqlite.backend(), DatabaseBackend::Sqlite);
        assert!(DbDialect::Sqlite.is_sqlite());
    }

    #[tokio::test]
    async fn database_reports_sqlite_backend() {
        let db = crate::Database::connect_in_memory()
            .await
            .expect("in-memory database");
        assert_eq!(db.backend(), DatabaseBackend::Sqlite);
        assert_eq!(db.dialect(), DbDialect::Sqlite);
        assert!(db.is_sqlite());
    }
}
