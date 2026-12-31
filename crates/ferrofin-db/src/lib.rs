//! SQLite persistence for Ferrofin — port of Jellyfin's `Jellyfin.Database`.
//!
//! **sqlx + SQLite** (runtime queries — no compile-time `query!` macros, so no
//! `DATABASE_URL` is needed to build). Provides the active-schema entity row
//! structs (`FromRow`), a single `m0001_initial` migration reflecting the EF
//! model snapshot's head schema, and a `Database` connection handle. The
//! crates that read the entities build the `ferrofin-model` DTOs from them.
//!
//! The commented-out richer per-type schema in the C# `JellyfinDbContext`
//! (Movie/Episode/Metadata tables) is NOT active upstream and is not ported.

pub mod art;
pub mod cluster;
pub mod cluster_leases;
pub mod cluster_livetv;
pub mod cluster_quick_connect;
pub mod cluster_scan_requests;
pub mod cluster_sessions;
pub mod cluster_syncplay;
pub mod cluster_transcodes;
pub mod copy;
pub mod database;
pub mod dialect;
pub mod entities;
pub mod enums;
pub mod error;
pub mod export;
pub mod invalidation;
pub mod item_data;
pub mod live_tv_clean;
pub mod normalized_usernames;
mod placeholders;
pub mod postgres;
pub mod presentation_key;
pub mod repair_markers;
pub mod request_time;
pub mod row_cache;
pub mod schema_compat;
pub mod sql;
mod sqlite_casing;
#[cfg(target_os = "linux")]
mod sqlite_mapping;
mod sqlite_now;
mod sqlite_plans;
pub mod sqlite_random;
pub mod store;
#[cfg(any(test, feature = "test-util"))]
pub mod test_support;
mod wal_checkpoints;
mod writer_holds;

pub use database::{
    AdoptionState, DEFAULT_STATEMENT_CACHE_CAPACITY, Database, ImageParentRow,
    JELLYFIN_GENERATIONS, JellyfinGeneration, MigrationHistory, STARTED_KEY, SqliteTuning,
    init_sqlite, inspect_migration_history, schema_head,
};

/// How many ids one unpadded `IN (…)` query binds at a time, and the most
/// parameters one multi-row insert binds (`BATCH_BIND_CHUNK / columns` rows a
/// statement). The request-path reads pad their lists instead and chunk by
/// [`list_max`](sql::Backend::list_max).
///
/// SQLite's own ceiling is far higher: sqlx links the bundled SQLite
/// (`libsqlite3-sys`'s `bundled` feature), which keeps the default
/// `SQLITE_MAX_VARIABLE_NUMBER` of 32,766. This value was sized for the 999 of
/// SQLite before 3.32. A larger one makes longer statements and, through
/// [`PADDED_LIST_MAX`], re-shapes every padded read in the statement cache, so
/// measure it before raising it.
pub const BATCH_BIND_CHUNK: usize = 500;

/// The placeholder item row the initial migration seeds (C# `PlaceholderId`),
/// in its stored GUID form; every real query excludes it.
pub const PLACEHOLDER_ITEM_ID: &str = "00000000-0000-0000-0000-000000000001";
pub use error::{DbError, Result};
pub use placeholders::{
    PADDED_LIST_MAX, numbered_placeholders, padded_in_chunks, padded_in_list, power_of_two_chunks,
    values_rows,
};
