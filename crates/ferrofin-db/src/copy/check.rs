//! What the export to Jellyfin asks of a PostgreSQL database before it writes
//! anything: whether [`super::postgres_to_sqlite`] would take it, and its size.

use sqlx::Connection as _;

use super::{Side, connect, refused};
use crate::Result;
use crate::export::refusal::{self, Records};
use crate::postgres::PostgresSettings;

/// Refuses the PostgreSQL database `source` names while a server or another copy
/// uses it, and one that a start of `build` has not left, as the copy itself does.
/// Returns its size in bytes, indexes included: about what its rows take in a
/// SQLite file. It reads no row of the library and changes nothing.
///
/// # Errors
/// As [`super::postgres_to_sqlite`].
pub(crate) async fn check(source: &PostgresSettings, build: &str) -> Result<u64> {
    let mut conn = connect(source).await?;
    let mut side = Side::Postgres(&mut conn);
    let records = Records::read(&mut side).await?;
    refusal::judge(&records, build).map_err(refused)?;
    let bytes = side
        .number("SELECT pg_database_size(current_database())".to_owned())
        .await?;
    // PostgreSQL ends the session some time after the connection closes, and until
    // then the copy that follows would find the claim taken.
    side.execute("SELECT pg_advisory_unlock_all()".to_owned())
        .await?;
    let _ = conn.close().await;
    Ok(bytes.unsigned_abs())
}
