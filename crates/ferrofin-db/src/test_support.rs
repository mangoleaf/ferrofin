//! The database other crates' tests open.
//!
//! Gated behind the `test-util` feature, which only `[dev-dependencies]` turn
//! on: no production build contains it.

use crate::Database;

pub mod postgres;

/// Opens a fresh in-memory database with the head schema applied.
///
/// # Panics
/// When the database cannot be opened or migrated.
pub async fn test_db() -> Database {
    let db = Database::connect_in_memory()
        .await
        .expect("in-memory connect");
    db.run_migrations().await.expect("migrations apply");
    db
}
