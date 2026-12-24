//! Rebuild when a migrations directory changes.
//!
//! `sqlx::migrate!` embeds a directory at compile time but only watches the
//! files that existed at the last expansion — ADDING a migration would
//! otherwise ship stale embedded migrations until an unrelated rebuild.

fn main() {
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=migrations-postgres");
}
