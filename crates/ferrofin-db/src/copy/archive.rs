//! The database in a backup archive, for a server on PostgreSQL. An archive
//! holds a SQLite file whatever the server that wrote it runs on, so a restore
//! can change the one for the other.

use std::path::Path;

use sqlx::Connection as _;
use sqlx::postgres::PgConnectOptions;

use super::side::{Shape, literal};
use super::{
    ADOPTION, CopyReport, Existing, NO_LIMITS, Side, compare_shapes, create, fill, lock, open,
    prove, refused, shared, tables, transfer,
};
use crate::export::drop_objects::quoted;
use crate::export::refusal::{self, Records};
use crate::postgres::PostgresSettings;
use crate::{Database, Result, STARTED_KEY};

/// The first release that runs on PostgreSQL. Data that a start of an earlier
/// one left can still wait for a repair that runs on SQLite only
/// ([`repair_markers`](crate::repair_markers)).
const FIRST_POSTGRES_RELEASE: [u64; 3] = [1, 7, 0];

/// How an archive that PostgreSQL does not take gets there all the same.
const THROUGH_SQLITE: &str = "Restore it on a server that runs on SQLite, start this release there \
                              once, stop it, then run `ferrofin-server database copy --to postgres`";

/// Why the server on PostgreSQL that runs `build` does not restore what the
/// Ferrofin version `written_by` left, `None` when it does. Both may have the
/// tag's `v`. `build` itself always passes: one between two releases is named
/// after the last one.
#[must_use]
pub fn unsupported_release(written_by: &str, build: &str) -> Option<String> {
    let supported =
        written_by == build || release(written_by).is_some_and(|is| is >= FIRST_POSTGRES_RELEASE);
    let [major, minor, patch] = FIRST_POSTGRES_RELEASE;
    (!supported).then(|| {
        format!(
            "it comes from Ferrofin {written_by}, and PostgreSQL takes only what \
             {major}.{minor}.{patch} or a later release left. {THROUGH_SQLITE}"
        )
    })
}

/// The release `version` is, or comes after: `1.7.0` of `v1.7.0-12-gabc123def456`.
fn release(version: &str) -> Option<[u64; 3]> {
    let numbers = version.trim_prefix('v').split(['-', '+']).next()?;
    let numbers: Vec<u64> = numbers
        .split('.')
        .map(|number| number.parse().ok())
        .collect::<Option<_>>()?;
    numbers.try_into().ok()
}

/// Whether PostgreSQL takes the archived database that records `records`.
fn judge(records: &Records, build: &str) -> std::result::Result<(), String> {
    let head = records.head.ok_or(refusal::NOT_FERROFINS)?;
    refusal::not_newer(head)?;
    let Some(started_by) = records.meta.get(STARTED_KEY) else {
        return Err(format!(
            "the backup records no start of Ferrofin that got through its start-time conversions. \
             {THROUGH_SQLITE}"
        ));
    };
    if let Some(reason) = unsupported_release(started_by, build) {
        return Err(reason);
    }
    refusal::history(records)
        .map(drop)
        .map_err(|reason| format!("{reason}. {THROUGH_SQLITE}"))
}

/// Writes the PostgreSQL database that `options` name into a new SQLite file at
/// `dest`, as it is at one moment, for the archive of a server of `build` that
/// goes on reading and writing it. Only a migration waits until it is done.
///
/// # Errors
/// As [`super::postgres_to_sqlite`]. What `dest` holds then is of no use.
pub(crate) async fn snapshot(options: &PgConnectOptions, dest: &Path, build: &str) -> Result<()> {
    let mut conn = crate::postgres::open(options).await?;
    let mut side = Side::Postgres(&mut conn);
    side.execute(NO_LIMITS.to_owned()).await?;
    let there = side.shape().await?;
    let mut file = create(dest, &there, true).await?;
    let to = Side::Sqlite(&mut file).shape().await?;
    let (from, others): (Shape, Shape) = there
        .into_iter()
        .partition(|(table, _)| to.contains_key(table));
    if !others.is_empty() {
        tracing::warn!(
            tables = ?others.keys().collect::<Vec<_>>(),
            "the backup leaves out the tables in the database that are not Ferrofin's"
        );
    }

    let mut reading = conn
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    // Before the first query, which is when the transaction starts to see one
    // state: a table that is rewritten after that is empty in it.
    lock(&mut reading, &from, "ACCESS SHARE").await?;
    let records = Records::read(&mut Side::Postgres(&mut reading)).await?;
    // A newer release, started beside this server, can have migrated it.
    refusal::not_newer(records.head.unwrap_or_default()).map_err(refused)?;
    let tables = tables::read(&mut reading, &shared(&from, &to)).await?;
    let mut source = Side::Postgres(&mut reading);
    compare_shapes(&mut source, &from, &to).await?;
    let mut writing = file.begin_with("BEGIN").await?;
    let survey = transfer(&mut source, &mut Side::Sqlite(&mut writing), &tables).await?;
    writing.commit().await?;
    drop(reading);
    let _ = conn.close().await;

    let mut written = Side::Sqlite(&mut file);
    prove(&mut written, &tables, &survey.digests).await?;
    if records.adoption.is_none() {
        written
            .execute(format!("DROP TABLE {}", quoted(ADOPTION)))
            .await?;
    }
    // Missing when a start-time conversion failed. That one runs at the next
    // start, on either database, because its own marker is missing too. This
    // record is about the repairs that run on SQLite only, and no data that
    // needs one of them gets into a PostgreSQL database.
    if !records.meta.contains_key(STARTED_KEY) {
        written
            .execute(format!(
                r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES ({}, {})"#,
                literal(STARTED_KEY),
                literal(build)
            ))
            .await?;
    }
    refusal::consistent(&mut file).await?;
    file.close().await?;
    Ok(())
}

/// Fills the PostgreSQL database `target` names with the rows of `file`, the
/// database of a backup archive, in one transaction. `file` has to be a copy of
/// its own: it is brought to the last migration of `build`, this one, first.
///
/// With [`Existing::Replace`], for the server that restarts to restore, a server
/// that is still connected to `target` gets a few seconds to end.
///
/// # Errors
/// As [`super::sqlite_to_postgres`], and with the reason when the archive comes
/// from a release that does not run on PostgreSQL, from a newer one than this,
/// or from a start that did not finish.
pub async fn restore(
    file: &Path,
    target: &PostgresSettings,
    existing: Existing,
    build: &str,
) -> Result<CopyReport> {
    let mut conn = open(file).await?;
    let records = Records::read(&mut Side::Sqlite(&mut conn)).await?;
    conn.close().await?;
    judge(&records, build).map_err(refused)?;
    // What a start on SQLite does with the file.
    let db =
        Database::connect_tuned(&format!("sqlite://{}", file.display()), Some(1), None).await?;
    let migrated = db.run_migrations().await;
    db.close().await;
    migrated?;
    fill(file, target, existing, |_| Ok(())).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_release_that_runs_on_postgresql_or_this_build_is_taken() {
        for (written_by, build) in [
            ("v1.7.0", "v1.8.0"),
            ("1.7.0", "1.7.0"),
            ("v1.7.0-rc.1", "v1.7.0"),
            ("v1.7.1-12-gabc123def456", "v1.9.0"),
            ("v2.0.0", "v2.1.0"),
            ("v1.10.0", "v1.11.0"),
            // Builds between releases, and one without a tag.
            ("v1.6.2-396-g00a17a3ad", "v1.6.2-396-g00a17a3ad"),
            ("00a17a3ad", "00a17a3ad"),
        ] {
            assert_eq!(unsupported_release(written_by, build), None, "{written_by}");
        }
        for written_by in [
            "v1.6.2",
            "v1.6.2-396-g00a17a3ad",
            "0.0.0",
            "1.7",
            "1.7.0.1",
            "00a17a3ad",
            "",
        ] {
            let reason = unsupported_release(written_by, "v1.7.0").expect(written_by);
            assert!(
                reason.starts_with(&format!(
                    "it comes from Ferrofin {written_by}, and PostgreSQL takes only what 1.7.0 \
                     or a later release left. Restore it on a server that runs on SQLite"
                )),
                "{reason}"
            );
        }
    }
}
