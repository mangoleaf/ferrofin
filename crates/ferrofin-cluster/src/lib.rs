//! Multi-replica coordination for Ferrofin on PostgreSQL.
//!
//! A Ferrofin cluster keeps every piece of shared state a second replica needs
//! in the database (`docs/investigations/postgres-ha-state-design.md`). This
//! crate is the runtime over it, one module per mechanism:
//!
//! - [`messaging`]: the durable cross-pod bus (an outbox table plus
//!   `LISTEN`/`NOTIFY` as a wake-up, `HA-02`);
//! - [`presence`]: which pods are in the cluster and their role (`HA-10`);
//! - [`cache`]: the version every process-local cache entry is checked against
//!   (`HA-18`);
//! - [`config`]: the per-key configuration write lock (`HA-09`).
//!
//! The tables and their SQL live in `ferrofin_db::cluster` (migration
//! `0066_cluster_bus.sql`), so the same statements run on both backends. The
//! cluster runtime itself is meant for PostgreSQL; on SQLite the tables exist
//! but the server keeps its single-process behaviour.

pub mod cache;
pub mod config;
pub mod messaging;
pub mod presence;

/// Why a cluster operation failed.
#[derive(Debug, thiserror::Error)]
pub enum ClusterError {
    /// The database refused the statement.
    #[error(transparent)]
    Database(#[from] ferrofin_db::DbError),
    /// The bus refused the message.
    #[error(transparent)]
    Bus(#[from] messaging::Error),
    /// A cluster operation was given a value outside its contract.
    #[error("invalid cluster parameter: {0}")]
    InvalidParameter(String),
}
