//! The HA Quick Connect table's SQL: pending and authorized pairing requests.
//!
//! The table is created by migration `0069_cluster_syncplay_quickconnect.sql`;
//! the runtime that drives it lives in `ferrofin-core`'s Quick Connect manager
//! (`docs/investigations/postgres-ha-state-design.md`, section 4.6). Everything
//! here runs through [`crate::sql`] so the same statements run on SQLite and
//! PostgreSQL, and every deadline is compared with the database clock
//! ([`crate::dialect::now_ms`]), never a process clock.
//!
//! On SQLite the table exists and the functions work, but the server keeps its
//! single-process maps; the single process keeps its in-process behaviour.
//!
//! `Result` is the one column beyond the design's list: the manager keeps the
//! `AuthenticationResult` minted at authorization, and the secret exchange
//! answers its session and access token as they are instead of authenticating
//! again.

use crate::dialect::now_ms_sql;
use crate::sql::{self, Conn};
use crate::{DbError, Result};

/// One row of `FerrofinQuickConnectRequests`.
///
/// Times are database milliseconds; `authenticated` and the one-time
/// `claimed_at_ms` are the pairing's state machine.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct RequestRecord {
    /// The user-facing code.
    pub code: String,
    /// The secret given to the device.
    pub secret: String,
    /// The authorizing user, in Jellyfin's stored GUID form; `None` until
    /// authorized.
    pub user_id: Option<String>,
    /// The requesting device id.
    pub device_id: Option<String>,
    /// The requesting device name.
    pub device_name: Option<String>,
    /// The requesting client application.
    pub client: Option<String>,
    /// The client application version.
    pub application_version: Option<String>,
    /// The remote address key that initiated the request.
    pub remote_ip: Option<String>,
    /// Whether the code was authorized (0/1).
    pub authenticated: i64,
    /// When the secret was exchanged, in database milliseconds (`None` = not
    /// yet): one-time use is this claim.
    pub claimed_at_ms: Option<i64>,
    /// When the request was created, in database milliseconds.
    pub created_at_ms: i64,
    /// When it stops being valid, in database milliseconds.
    pub expires_at_ms: i64,
    /// The authorized `AuthenticationResultData` JSON, written on authorize.
    pub result: Option<String>,
}

/// Every column, in table order.
macro_rules! columns {
    () => {
        r#""Code", "Secret", "UserId", "DeviceId", "DeviceName", "Client",
    "ApplicationVersion", "RemoteIp", "Authenticated", "ClaimedAtMs", "CreatedAtMs",
    "ExpiresAtMs", "Result""#
    };
}

/// Deletes every request whose expiry passed, and returns how many.
///
/// # Errors
/// A database error.
pub async fn expire(conn: &mut Conn<'_>) -> Result<u64> {
    const SQL: &str = concat!(
        r#"DELETE FROM "FerrofinQuickConnectRequests" WHERE "ExpiresAtMs" <= "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Inserts one request, expiring `ttl_ms` from the database clock.
///
/// # Errors
/// A database error.
pub async fn insert(conn: &mut Conn<'_>, request: &RequestRecord, ttl_ms: i64) -> Result<()> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinQuickConnectRequests"
               ("Code", "Secret", "UserId", "DeviceId", "DeviceName", "Client",
                "ApplicationVersion", "RemoteIp", "Authenticated", "ClaimedAtMs",
                "CreatedAtMs", "ExpiresAtMs", "Result")
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, NULL, "#,
        now_ms_sql!(),
        r#", "#,
        now_ms_sql!(),
        r#" + ?9, NULL)"#
    );
    sql::query(SQL)
        .bind(request.code.as_str())
        .bind(request.secret.as_str())
        .bind(request.user_id.as_deref())
        .bind(request.device_id.as_deref())
        .bind(request.device_name.as_deref())
        .bind(request.client.as_deref())
        .bind(request.application_version.as_deref())
        .bind(request.remote_ip.as_deref())
        .bind(ttl_ms)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?;
    Ok(())
}

/// The request with `code`, if any.
///
/// # Errors
/// A database error.
pub async fn by_code(conn: &mut Conn<'_>, code: &str) -> Result<Option<RequestRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinQuickConnectRequests" WHERE "Code" = ?1"#
    );
    sql::query_as::<RequestRecord>(SQL)
        .bind(code)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// The request with `secret`, if any.
///
/// # Errors
/// A database error.
pub async fn by_secret(conn: &mut Conn<'_>, secret: &str) -> Result<Option<RequestRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        columns!(),
        r#" FROM "FerrofinQuickConnectRequests" WHERE "Secret" = ?1"#
    );
    sql::query_as::<RequestRecord>(SQL)
        .bind(secret)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Every pending code, for drawing a free one.
///
/// # Errors
/// A database error.
pub async fn codes(conn: &mut Conn<'_>) -> Result<Vec<String>> {
    sql::query_scalar::<String>(r#"SELECT "Code" FROM "FerrofinQuickConnectRequests""#)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// How many unauthenticated requests `remote_ip` holds, or all of them when
/// `remote_ip` is `None`.
///
/// # Errors
/// A database error.
pub async fn pending_for_ip(conn: &mut Conn<'_>, remote_ip: Option<&str>) -> Result<i64> {
    const SOME: &str = r#"SELECT COUNT(*) FROM "FerrofinQuickConnectRequests"
           WHERE "Authenticated" = 0 AND "RemoteIp" = ?1"#;
    const NONE: &str = r#"SELECT COUNT(*) FROM "FerrofinQuickConnectRequests"
           WHERE "Authenticated" = 0 AND "RemoteIp" IS NULL"#;
    match remote_ip {
        Some(ip) => sql::query_scalar::<i64>(SOME)
            .bind(ip)
            .fetch_one(&mut *conn)
            .await
            .map_err(DbError::from),
        None => sql::query_scalar::<i64>(NONE)
            .fetch_one(&mut *conn)
            .await
            .map_err(DbError::from),
    }
}

/// How many unauthenticated requests the server holds from every address.
///
/// # Errors
/// A database error.
pub async fn pending_total(conn: &mut Conn<'_>) -> Result<i64> {
    sql::query_scalar::<i64>(
        r#"SELECT COUNT(*) FROM "FerrofinQuickConnectRequests" WHERE "Authenticated" = 0"#,
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(DbError::from)
}

/// Deletes `count` of `remote_ip`'s oldest unauthenticated requests.
///
/// # Errors
/// A database error.
pub async fn drop_oldest_for_ip(
    conn: &mut Conn<'_>,
    remote_ip: Option<&str>,
    count: i64,
) -> Result<u64> {
    const SOME: &str = r#"DELETE FROM "FerrofinQuickConnectRequests" WHERE "Code" IN (
           SELECT "Code" FROM "FerrofinQuickConnectRequests"
            WHERE "Authenticated" = 0 AND "RemoteIp" = ?1
            ORDER BY "CreatedAtMs", "Code" LIMIT ?2)"#;
    const NONE: &str = r#"DELETE FROM "FerrofinQuickConnectRequests" WHERE "Code" IN (
           SELECT "Code" FROM "FerrofinQuickConnectRequests"
            WHERE "Authenticated" = 0 AND "RemoteIp" IS NULL
            ORDER BY "CreatedAtMs", "Code" LIMIT ?1)"#;
    if count <= 0 {
        return Ok(0);
    }
    let changed = match remote_ip {
        Some(ip) => {
            sql::query(SOME)
                .bind(ip)
                .bind(count)
                .execute(&mut *conn)
                .await?
        }
        None => sql::query(NONE).bind(count).execute(&mut *conn).await?,
    };
    Ok(changed.rows_affected())
}

/// Deletes `count` of the server's oldest unauthenticated requests from any
/// address.
///
/// # Errors
/// A database error.
pub async fn drop_oldest(conn: &mut Conn<'_>, count: i64) -> Result<u64> {
    const SQL: &str = r#"DELETE FROM "FerrofinQuickConnectRequests" WHERE "Code" IN (
           SELECT "Code" FROM "FerrofinQuickConnectRequests"
            WHERE "Authenticated" = 0
            ORDER BY "CreatedAtMs", "Code" LIMIT ?1)"#;
    if count <= 0 {
        return Ok(0);
    }
    Ok(sql::query(SQL)
        .bind(count)
        .execute(&mut *conn)
        .await?
        .rows_affected())
}

/// Marks `code` authorized, returning the request as it was, or `None` when it
/// is unknown, already authorized, expired or claimed.
///
/// The update is the guard: the winner of two concurrent authorizations is
/// decided by the database.
///
/// # Errors
/// A database error.
pub async fn claim_authorization(conn: &mut Conn<'_>, code: &str) -> Result<Option<RequestRecord>> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinQuickConnectRequests" SET "Authenticated" = 1
            WHERE "Code" = ?1 AND "Authenticated" = 0 AND "ClaimedAtMs" IS NULL
              AND "ExpiresAtMs" > "#,
        now_ms_sql!(),
        r#"
            RETURNING "#,
        columns!()
    );
    sql::query_as::<RequestRecord>(SQL)
        .bind(code)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Records the authorizing user and the minted result, and pushes the request's
/// expiry one minute out so the device can still observe the authorization.
///
/// # Errors
/// A database error.
pub async fn finish_authorization(
    conn: &mut Conn<'_>,
    code: &str,
    user_id: &str,
    result_json: &str,
) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinQuickConnectRequests"
              SET "UserId" = ?1, "Result" = ?2, "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + 60000
            WHERE "Code" = ?3"#
    );
    Ok(sql::query(SQL)
        .bind(user_id)
        .bind(result_json)
        .bind(code)
        .execute(&mut *conn)
        .await?
        .rows_affected())
}

/// Undoes [`claim_authorization`] after a failed session creation, so a
/// transient error does not burn the code.
///
/// # Errors
/// A database error.
pub async fn revert_authorization(conn: &mut Conn<'_>, code: &str) -> Result<u64> {
    Ok(sql::query(
        r#"UPDATE "FerrofinQuickConnectRequests" SET "Authenticated" = 0
            WHERE "Code" = ?1 AND "Result" IS NULL AND "ClaimedAtMs" IS NULL"#,
    )
    .bind(code)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// Claims the authorized request `secret` one time, returning its stored
/// result. The second caller gets no row.
///
/// # Errors
/// A database error.
pub async fn claim(conn: &mut Conn<'_>, secret: &str) -> Result<Option<RequestRecord>> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinQuickConnectRequests" SET "ClaimedAtMs" = "#,
        now_ms_sql!(),
        r#"
            WHERE "Secret" = ?1 AND "Authenticated" = 1 AND "ClaimedAtMs" IS NULL
              AND "ExpiresAtMs" > "#,
        now_ms_sql!(),
        r#" AND "Result" IS NOT NULL
            RETURNING "#,
        columns!()
    );
    sql::query_as::<RequestRecord>(SQL)
        .bind(secret)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}
