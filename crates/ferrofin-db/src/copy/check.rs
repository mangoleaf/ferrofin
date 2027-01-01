//! What the export to Jellyfin asks of a PostgreSQL database before it writes
//! anything: whether [`super::postgres_to_sqlite`] would take it, and its size.

use std::time::Duration;

use super::{APPLICATION, Side, claim, refused, release};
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
    let mut conn = crate::postgres::connect_one(source, APPLICATION).await?;
    let checked = async {
        claim(&mut conn, Duration::ZERO).await?;
        let mut side = Side::Postgres(&mut conn);
        let records = Records::read(&mut side).await?;
        refusal::judge(&records, build).map_err(refused)?;
        side.number("SELECT pg_database_size(current_database())".to_owned())
            .await
    }
    .await;
    // The copy that follows needs the claim.
    release(conn).await;
    checked.map(i64::unsigned_abs)
}
