//! No two migrations share a version, and the two chains keep in step.
//!
//! sqlx takes a migration's version from the number before the first `_` in its file name
//! and records each applied version once in `_sqlx_migrations`. Two pull requests that each
//! took the next free number add two different files, so git merges them without a
//! conflict and `sqlx::migrate!` builds both into the chain. A fresh database then fails
//! to boot when the second one's row hits the table's primary key, and a database that
//! already applied one of them refuses the other (`VersionMismatch`). This test fails CI
//! instead, naming both.
//!
//! Fixing it, so that every database runs the chain in number order:
//! - a pull request merged into its base: the one that merged second renumbers its own
//!   migration above the base's last migration and every open pull request's into that base;
//! - `main` merged into a release branch: `main`'s keeps its number, and the release branch's
//!   unreleased migrations move above `main`'s last migration, keeping their order.
//!
//! Update every reference to a moved number (`REBUILD_MIGRATIONS`, `.pre-00NN` snapshot names,
//! docs), delete its old checksum line by hand (each chain has its own file of them), then
//! regenerate the checksums (`migration_immutability.rs`).
//!
//! The PostgreSQL chain starts with a baseline that creates what the SQLite chain up to
//! its number leaves. Every later SQLite migration has a PostgreSQL file of the same
//! number, and the reverse. A SQLite migration that moves takes its PostgreSQL file along.

use std::collections::BTreeMap;

use rstest::rstest;
use sqlx::migrate::Migrator;

static SQLITE: Migrator = sqlx::migrate!("./migrations");
static POSTGRES: Migrator = sqlx::migrate!("./migrations-postgres");

/// The PostgreSQL migrations that hold no SQL, each with the reason: the Rust code that
/// does its work, or why that database needs none. None yet.
///
/// Rust does the work where the SQLite file calls a Rust function PostgreSQL does not
/// have (`ferrofin_sort_name`, as `0031` does), or where a Rust step follows the file (as
/// for `0030`): add the call to `postgres::schema::migrate`. The test cannot see that a file which
/// does hold SQL needs such a step too: CONTRIBUTING.md says so.
const NO_SQL_ON_POSTGRES: &[(i64, &str)] = &[];

/// A chain as the counterpart rule sees it: each version with its SQL.
type Chain<'a> = BTreeMap<i64, &'a str>;

fn chain(migrator: &Migrator) -> Chain<'_> {
    migrator
        .iter()
        .filter(|m| !m.migration_type.is_down_migration())
        .map(|m| (m.version, m.sql.as_str()))
        .collect()
}

/// Whether `sql` holds nothing but comments. The last `/*` first, since they nest.
fn is_empty(sql: &str) -> bool {
    let mut sql = sql.to_owned();
    while let Some(start) = sql.rfind("/*") {
        let end = sql[start..]
            .find("*/")
            .map_or(sql.len(), |at| start + at + 2);
        sql.replace_range(start..end, "");
    }
    sql.lines()
        .map(str::trim)
        .all(|line| line.is_empty() || line.starts_with("--"))
}

/// Every way the two chains are out of step.
fn out_of_step(sqlite: &Chain, postgres: &Chain, no_sql: &[(i64, &str)]) -> Vec<String> {
    let baseline = *postgres.keys().next().expect("a PostgreSQL baseline");
    let mut problems = Vec::new();
    if !sqlite.contains_key(&baseline) {
        problems.push(format!(
            "the PostgreSQL baseline {baseline:04} has the number of no SQLite migration"
        ));
    }
    let after =
        |chain: &Chain| -> Vec<i64> { chain.keys().copied().filter(|v| *v > baseline).collect() };
    for (chain, directory, other, other_directory) in [
        (sqlite, "migrations", postgres, "migrations-postgres"),
        (postgres, "migrations-postgres", sqlite, "migrations"),
    ] {
        for version in after(chain) {
            if !other.contains_key(&version) {
                problems.push(format!(
                    "migration {version:04} is in {directory}/ only: add {other_directory}/{version:04}_*.sql \
                     with the same change, or, when that database needs none, with a comment that says why \
                     (a PostgreSQL file without SQL is also listed in NO_SQL_ON_POSTGRES)"
                ));
            }
        }
    }
    for version in after(postgres) {
        if is_empty(postgres[&version]) && !no_sql.iter().any(|(listed, _)| *listed == version) {
            problems.push(format!(
                "migrations-postgres/{version:04} is empty: list it in NO_SQL_ON_POSTGRES with the Rust \
                 code that does its work, or with the reason PostgreSQL needs none"
            ));
        }
    }
    problems
}

#[test]
fn the_two_chains_are_in_step() {
    let problems = out_of_step(&chain(&SQLITE), &chain(&POSTGRES), NO_SQL_ON_POSTGRES);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    for (version, reason) in NO_SQL_ON_POSTGRES {
        let listed = chain(&POSTGRES)
            .get(version)
            .is_some_and(|sql| is_empty(sql));
        assert!(
            listed && !reason.is_empty(),
            "NO_SQL_ON_POSTGRES lists {version:04}: it needs a reason, and a PostgreSQL file without SQL"
        );
    }
}

/// The rule against chains where 0002 is the baseline, and 0009 is listed as
/// having no SQL.
#[rstest]
#[case::in_step(&[(3, "ALTER TABLE a")], &[(3, "-- why\nALTER TABLE a")], &[])]
#[case::sqlite_only(&[(3, "ALTER TABLE a")], &[], &["migration 0003 is in migrations/ only"])]
#[case::postgres_only(&[], &[(3, "ALTER TABLE a")], &["migration 0003 is in migrations-postgres/ only"])]
#[case::empty(
    &[(3, "UPDATE a SET b = ferrofin_sort_name(c)")],
    &[(3, "-- nothing\n\n/* at\n/* all */ */\n")],
    &["migrations-postgres/0003 is empty"]
)]
#[case::empty_and_listed(&[(9, "UPDATE a SET b = ferrofin_sort_name(c)")], &[(9, "-- in Rust")], &[])]
fn a_migration_without_its_counterpart_is_refused(
    #[case] sqlite: &[(i64, &'static str)],
    #[case] postgres: &[(i64, &'static str)],
    #[case] expected: &[&str],
) {
    // The baseline stands for 0001 too, which has no PostgreSQL file.
    let before = [(1, "CREATE TABLE a"), (2, "CREATE TABLE b")];
    let sqlite = before.iter().chain(sqlite).copied().collect();
    let postgres = before[1..].iter().chain(postgres).copied().collect();
    let problems = out_of_step(&sqlite, &postgres, &[(9, "a reason")]);
    assert_eq!(problems.len(), expected.len(), "{problems:?}");
    for (problem, start) in problems.iter().zip(expected) {
        assert!(problem.starts_with(start), "{problem}");
    }
}

/// What PostgreSQL only runs outside a transaction (`CREATE INDEX CONCURRENTLY`,
/// `VACUUM`) cannot be in a migration: the command that copies a SQLite database
/// over runs the chain inside its own transaction, and a migration that gave up
/// waiting for a lock is tried again, so it has to have been rolled back whole.
#[test]
fn every_postgres_migration_runs_in_a_transaction() {
    let outside: Vec<i64> = POSTGRES
        .iter()
        .filter(|m| m.no_tx)
        .map(|m| m.version)
        .collect();
    assert!(
        outside.is_empty(),
        "migrations-postgres/ files with `-- no-transaction`: {outside:?}"
    );
}

#[rstest]
#[case::sqlite(&SQLITE, "migrations")]
#[case::postgres(&POSTGRES, "migrations-postgres")]
fn no_two_migrations_share_a_version(#[case] chain: &Migrator, #[case] directory: &str) {
    let mut by_version: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    // A reversible migration's `.down.sql` shares its `.up.sql`'s version by design.
    for m in chain
        .iter()
        .filter(|m| !m.migration_type.is_down_migration())
    {
        by_version
            .entry(m.version)
            .or_default()
            .push(format!("\"{}\"", m.description));
    }
    let shared: Vec<String> = by_version
        .iter()
        .filter(|(_, names)| names.len() > 1)
        .map(|(v, names)| {
            format!(
                "migration version {v:04} is used by {} migrations ({}; the files in {directory}/ numbered {v}). \
                 A pull request that merged second renumbers its own above the base's last migration and \
                 every open pull request's into that base; when main merges into a release branch, main's \
                 keeps its number and the release branch's unreleased migrations move above main's last \
                 migration, in order. Update every reference to a moved number (REBUILD_MIGRATIONS, \
                 .pre-00NN snapshot names, docs), delete each moved migration's old checksum line by hand and \
                 regenerate the checksums (migration_immutability.rs; crates/ferrofin-db/tests/migration_versions.rs explains).",
                names.len(),
                names.join(", ")
            )
        })
        .collect();
    assert!(shared.is_empty(), "{}", shared.join("\n"));
}
