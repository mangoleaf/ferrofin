//! The schema compatibility level (`HA-10`, design section 5.3).
//!
//! A binary is ready to serve a database when the database's
//! `FerrofinMeta.SchemaCompatLevel` lies in this binary's
//! `[MIN_SCHEMA_COMPAT, MAX_SCHEMA_COMPAT]`. Expand migrations leave the level
//! alone, so the previous release stays ready during a rolling update; a
//! contract migration raises it in the same file that contracts.

use crate::sql::{self, Conn};
use crate::{Database, Result};

/// The `FerrofinMeta` key that stores the compatibility level.
pub const SCHEMA_COMPAT_KEY: &str = "SchemaCompatLevel";

/// The oldest database schema level this binary can serve.
pub const MIN_SCHEMA_COMPAT: i64 = 1;
/// The newest database schema level this binary can serve.
pub const MAX_SCHEMA_COMPAT: i64 = 1;

/// The level stored in `FerrofinMeta`, or 0 when it is missing or unreadable.
///
/// # Errors
/// A database error.
pub async fn level(conn: &mut Conn<'_>) -> Result<i64> {
    let value: Option<String> =
        sql::query_scalar(r#"SELECT "Value" FROM "FerrofinMeta" WHERE "Key" = ?1"#)
            .bind(SCHEMA_COMPAT_KEY)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(parse_level(value.as_deref()))
}

/// [`level`] over a database handle, using the reader pool.
///
/// # Errors
/// A database error.
pub async fn level_of(db: &Database) -> Result<i64> {
    let value: Option<String> =
        sql::query_scalar(r#"SELECT "Value" FROM "FerrofinMeta" WHERE "Key" = ?1"#)
            .bind(SCHEMA_COMPAT_KEY)
            .fetch_optional(db.pool())
            .await?;
    Ok(parse_level(value.as_deref()))
}

/// Parses the stored value; a missing, empty or non-numeric value reads as 0.
#[must_use]
pub fn parse_level(value: Option<&str>) -> i64 {
    value
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

/// Whether this binary can serve a database at `level`.
#[must_use]
pub fn is_compatible(level: i64) -> bool {
    (MIN_SCHEMA_COMPAT..=MAX_SCHEMA_COMPAT).contains(&level)
}
