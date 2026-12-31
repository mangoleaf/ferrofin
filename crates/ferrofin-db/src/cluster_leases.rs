//! The HA lease table's SQL: run exclusivity and leader election with
//! monotonic fencing tokens.
//!
//! The table is created by migration `0070_cluster_leases.sql`; the runtime
//! that drives it lives in `ferrofin-core` (`docs/investigations/
//! postgres-ha-state-design.md`, section 4.7). Everything here runs through
//! [`crate::sql`] so the same statements run on SQLite and PostgreSQL, and
//! every deadline is compared with the database clock
//! ([`crate::dialect::now_ms`]): a lease written by one pod expires on every
//! pod at the same instant (HA-15).
//!
//! A fencing token only ever grows. Acquire bumps it, so a holder that lost its
//! lease (expiry, another pod) can never write again: its renew and its fenced
//! writes match the old token and update nothing (I3, HA-14).

use crate::dialect::now_ms_sql;
use crate::sql::{self, Conn};
use crate::{DbError, Result};

/// How long a lease lives without a renew, in milliseconds: the design's
/// default (60 s), renewed every third of it.
pub const DEFAULT_TTL_MS: i64 = 60_000;

/// One row of `FerrofinLeases`.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct Lease {
    /// `task:<task key>`, `sweep:syncplay`, `scan:worker`, ...
    pub name: String,
    /// The pod holding it (`None` = free).
    pub owner_instance_id: Option<String>,
    /// The monotonic fence: bumped on every acquire.
    pub fencing_token: i64,
    /// When the current owner acquired it, in database milliseconds.
    pub acquired_at_ms: Option<i64>,
    /// When it last renewed, in database milliseconds.
    pub renewed_at_ms: Option<i64>,
    /// When it stops being valid, in database milliseconds (0 = free).
    pub expires_at_ms: i64,
    /// Free-form owner metadata.
    pub metadata: Option<String>,
}

/// Every column of `FerrofinLeases`, in table order.
macro_rules! columns {
    () => {
        r#""Name", "OwnerInstanceId", "FencingToken", "AcquiredAtMs",
    "RenewedAtMs", "ExpiresAtMs", "Metadata""#
    };
}

/// Takes `name` for `owner` for `ttl_ms`, returning the fencing token, or
/// `None` when another owner holds an unexpired lease.
///
/// One atomic statement on both backends, as the design writes it: the
/// `ON CONFLICT` update only fires when the row is free or expired, and it
/// bumps the fence.
///
/// # Errors
/// A database error.
pub async fn acquire(
    conn: &mut Conn<'_>,
    name: &str,
    owner: &str,
    ttl_ms: i64,
    metadata: Option<&str>,
) -> Result<Option<i64>> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinLeases"
               ("Name", "OwnerInstanceId", "FencingToken", "AcquiredAtMs", "RenewedAtMs",
                "ExpiresAtMs", "Metadata")
           VALUES (?1, ?2, 1, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#" + ?3, ?4)
           ON CONFLICT ("Name") DO UPDATE SET
               "OwnerInstanceId" = excluded."OwnerInstanceId",
               "FencingToken"   = "FerrofinLeases"."FencingToken" + 1,
               "AcquiredAtMs"   = excluded."AcquiredAtMs",
               "RenewedAtMs"    = excluded."RenewedAtMs",
               "ExpiresAtMs"    = excluded."ExpiresAtMs",
               "Metadata"       = excluded."Metadata"
            WHERE "FerrofinLeases"."OwnerInstanceId" IS NULL
               OR "FerrofinLeases"."ExpiresAtMs" <= excluded."RenewedAtMs"
           RETURNING "FencingToken""#
    );
    sql::query_scalar::<i64>(SQL)
        .bind(name)
        .bind(owner)
        .bind(ttl_ms)
        .bind(metadata)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Pushes `name`'s expiry out for its current `(owner, token)`, returning
/// whether it still held it. A `false` means the lease was lost and the work
/// must stop at its next fence check.
///
/// # Errors
/// A database error.
pub async fn renew(
    conn: &mut Conn<'_>,
    name: &str,
    owner: &str,
    token: i64,
    ttl_ms: i64,
) -> Result<bool> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinLeases"
              SET "RenewedAtMs" = "#,
        now_ms_sql!(),
        r#", "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1
            WHERE "Name" = ?2 AND "OwnerInstanceId" = ?3 AND "FencingToken" = ?4
              AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(ttl_ms)
        .bind(name)
        .bind(owner)
        .bind(token)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected()
        == 1)
}

/// Releases `name` if `(owner, token)` still holds it; the fence stays, so a
/// later acquire gets a higher one.
///
/// # Errors
/// A database error.
pub async fn release(conn: &mut Conn<'_>, name: &str, owner: &str, token: i64) -> Result<bool> {
    Ok(sql::query(
        r#"UPDATE "FerrofinLeases"
              SET "OwnerInstanceId" = NULL, "ExpiresAtMs" = 0
            WHERE "Name" = ?1 AND "OwnerInstanceId" = ?2 AND "FencingToken" = ?3"#,
    )
    .bind(name)
    .bind(owner)
    .bind(token)
    .execute(&mut *conn)
    .await
    .map_err(DbError::from)?
    .rows_affected()
        == 1)
}

/// Expires `name` on the database clock (test/admin helper).
///
/// # Errors
/// A database error.
pub async fn expire(conn: &mut Conn<'_>, name: &str) -> Result<u64> {
    Ok(
        sql::query(r#"UPDATE "FerrofinLeases" SET "ExpiresAtMs" = 0 WHERE "Name" = ?1"#)
            .bind(name)
            .execute(&mut *conn)
            .await
            .map_err(DbError::from)?
            .rows_affected(),
    )
}

/// The lease row, if it exists.
///
/// # Errors
/// A database error.
pub async fn read(conn: &mut Conn<'_>, name: &str) -> Result<Option<Lease>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinLeases" WHERE "Name" = ?1"#
    );
    sql::query_as::<Lease>(SQL)
        .bind(name)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Whether `(owner, token)` still holds an unexpired `name`: the fence check
/// a write runs inside its own transaction before it touches the rows the
/// lease protects (I3).
///
/// # Errors
/// A database error.
pub async fn still_owned(conn: &mut Conn<'_>, name: &str, owner: &str, token: i64) -> Result<bool> {
    const SQLITE: &str = concat!(
        r#"SELECT "FencingToken" FROM "FerrofinLeases"
            WHERE "Name" = ?1 AND "OwnerInstanceId" = ?2 AND "FencingToken" = ?3
              AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    // PostgreSQL takes the row lock for the rest of the transaction, so a
    // takeover (an UPDATE of the same row) waits until the fenced write
    // commits: the check and the protected write are atomic across pods.
    const POSTGRES: &str = r#"SELECT "FencingToken" FROM "FerrofinLeases"
            WHERE "Name" = $1 AND "OwnerInstanceId" = $2 AND "FencingToken" = $3
              AND "ExpiresAtMs" > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint
            FOR UPDATE"#;
    Ok(sql::query_scalar::<i64>(SQLITE)
        .on_postgres(POSTGRES)
        .bind(name)
        .bind(owner)
        .bind(token)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)?
        .is_some())
}
