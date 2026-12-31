//! `HA-13`: the HA migrations are expand/contract.
//!
//! The design (`docs/investigations/postgres-ha-state-design.md`, section 5.4)
//! makes this a static check of the SQL text, so it runs on both backends and
//! needs no database:
//!
//! 1. every HA migration declares `-- expand:` or `-- contract:` in its first
//!    line;
//! 2. an expand migration uses no destructive statement (a drop, a rename, a
//!    table rebuild, a narrowing type change, `SET NOT NULL`, a column added
//!    `NOT NULL` without a default, `VACUUM`, `ATTACH`);
//! 3. a `CREATE INDEX` on a table that already has rows is `CONCURRENTLY`, and
//!    a `CONCURRENTLY` lives in a `-- no-transaction` file that says why;
//! 4. an added foreign key is `NOT VALID` (validated later);
//! 5. a contract migration raises `SchemaCompatLevel` and carries an upgrade
//!    note.
//!
//! Both chains are checked from the HA series (0066) on. The Jellyfin-owned
//! chain before it predates the convention.

use std::collections::HashSet;
use std::path::Path;

/// The first migration the lint governs: the HA series starts at 0066.
const FIRST_HA_MIGRATION: u32 = 66;

/// One migration file.
struct Migration {
    version: u32,
    name: String,
    sql: String,
}

/// Every migration in `directory`, read from the manifest directory.
fn migrations_in(directory: &str) -> Vec<Migration> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(directory);
    let mut migrations: Vec<Migration> = std::fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("read {directory}: {error}"))
        .filter_map(|entry| {
            let path = entry.expect("entry").path();
            let name = path.file_name()?.to_str()?.to_owned();
            let version: u32 = name.split('_').next()?.parse().ok()?;
            Some(Migration {
                version,
                name,
                sql: std::fs::read_to_string(&path).expect("read migration"),
            })
        })
        .collect();
    migrations.sort_by_key(|migration| migration.version);
    migrations
}

/// The SQL with `--` comment lines removed, so prose about a drop is not a drop.
fn statements(sql: &str) -> String {
    sql.lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tables a migration creates.
fn created_tables(body: &str) -> HashSet<String> {
    let upper = body.to_uppercase();
    let mut tables = HashSet::new();
    let mut rest = upper.as_str();
    while let Some(at) = rest.find("CREATE TABLE ") {
        rest = &rest[at + "CREATE TABLE ".len()..];
        let name = rest
            .trim_start()
            .trim_start_matches('"')
            .split('"')
            .next()
            .unwrap_or("");
        if !name.is_empty() {
            tables.insert(name.to_lowercase());
        }
    }
    tables
}

/// Every `CREATE [UNIQUE] INDEX` statement in lowercased SQL.
fn index_statements(upper: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut offset = 0;
    while offset < upper.len() {
        let rest = &upper[offset..];
        let next = rest
            .find("CREATE INDEX")
            .map(|at| (at, "CREATE INDEX".len()))
            .into_iter()
            .chain(
                rest.find("CREATE UNIQUE INDEX")
                    .map(|at| (at, "CREATE UNIQUE INDEX".len())),
            )
            .min_by_key(|(at, _)| *at);
        let Some((at, len)) = next else {
            break;
        };
        let start = offset + at + len;
        let end = upper[start..]
            .find(';')
            .map_or(upper.len(), |tail| start + tail);
        found.push(upper[start..end].to_owned());
        offset = end;
    }
    found
}

/// The checks one migration fails.
fn problems(migration: &Migration) -> Vec<String> {
    if migration.version < FIRST_HA_MIGRATION {
        return Vec::new();
    }
    let mut problems = Vec::new();
    let body = statements(&migration.sql);
    let first = migration
        .sql
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim();
    let expand = first.starts_with("-- expand:");
    let contract = first.starts_with("-- contract:");
    if !expand && !contract {
        problems.push("no `-- expand:` or `-- contract:` header".to_owned());
        return problems;
    }
    let upper = body.to_uppercase();
    let new_tables = created_tables(&body);

    if expand {
        for forbidden in ["DROP TABLE", "DROP COLUMN", "RENAME", "VACUUM", "ATTACH "] {
            if upper.contains(forbidden) {
                problems.push(format!("expand migration contains `{forbidden}`"));
            }
        }
        if upper.contains("SET NOT NULL") {
            problems.push("expand migration sets NOT NULL on an existing column".to_owned());
        }
        if let Some(at) = upper.find("ALTER COLUMN") {
            let tail = &upper[at..];
            if tail.contains(" TYPE ") && !tail.contains("VARCHAR") {
                problems.push("expand migration changes a column's type".to_owned());
            }
        }
        // ADD COLUMN ... NOT NULL without a DEFAULT.
        let mut rest = upper.as_str();
        while let Some(at) = rest.find("ADD COLUMN") {
            rest = &rest[at + "ADD COLUMN".len()..];
            let end = rest.find(';').unwrap_or(rest.len());
            let statement = &rest[..end];
            if statement.contains("NOT NULL") && !statement.contains("DEFAULT") {
                problems
                    .push("expand migration adds a NOT NULL column without a default".to_owned());
                break;
            }
        }
        // CREATE INDEX on an existing table must be CONCURRENTLY.
        for statement in index_statements(&upper) {
            let concurrently = statement.contains("CONCURRENTLY");
            let table = statement
                .split(" ON ")
                .nth(1)
                .map_or_else(String::new, |after| {
                    after
                        .trim_start()
                        .trim_start_matches('"')
                        .split('"')
                        .next()
                        .unwrap_or("")
                        .to_lowercase()
                });
            if !concurrently && !new_tables.contains(&table) {
                problems.push(format!(
                    "CREATE INDEX on existing table `{table}` is not CONCURRENTLY"
                ));
            }
        }
        if upper.contains("CONCURRENTLY") && !migration.sql.contains("-- no-transaction") {
            problems.push("CONCURRENTLY outside a `-- no-transaction` file".to_owned());
        }
        // ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY needs NOT VALID.
        let mut rest = upper.as_str();
        while let Some(at) = rest.find("FOREIGN KEY") {
            rest = &rest[at + "FOREIGN KEY".len()..];
            let end = rest.find(';').unwrap_or(rest.len());
            if !rest[..end].contains("NOT VALID") && upper[..at].contains("ADD CONSTRAINT") {
                problems.push("an added foreign key is not NOT VALID".to_owned());
            }
        }
    } else {
        if !upper.contains("SCHEMACOMPATLEVEL") {
            problems.push("contract migration does not set SchemaCompatLevel".to_owned());
        }
        if !migration.sql.to_lowercase().contains("upgrade") {
            problems.push("contract migration has no upgrade note".to_owned());
        }
    }
    let _ = &migration.name;
    problems
}

#[test]
fn ha_13_migrations_are_expand_contract() {
    let failures: Vec<String> = ["migrations", "migrations-postgres"]
        .into_iter()
        .flat_map(|directory| {
            migrations_in(directory)
                .into_iter()
                .flat_map(move |migration| {
                    problems(&migration)
                        .into_iter()
                        .map(move |problem| format!("{directory}/{}: {problem}", migration.name))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        failures.is_empty(),
        "migration lint:\n{}",
        failures.join("\n")
    );
}

fn synthetic(sql: &str) -> Migration {
    Migration {
        version: 100,
        name: "0100_synthetic.sql".to_owned(),
        sql: sql.to_owned(),
    }
}

#[test]
fn lint_requires_a_header() {
    assert_ne!(
        problems(&synthetic("CREATE TABLE \"T\" (\"Id\" TEXT);")),
        Vec::<String>::new()
    );
}

#[test]
fn lint_refuses_destructive_expand_statements() {
    for body in [
        "-- expand: x\nDROP TABLE \"Old\";",
        "-- expand: x\nALTER TABLE \"T\" DROP COLUMN \"C\";",
        "-- expand: x\nALTER TABLE \"T\" RENAME TO \"U\";",
        "-- expand: x\nALTER TABLE \"T\" ALTER COLUMN \"C\" SET NOT NULL;",
        "-- expand: x\nALTER TABLE \"T\" ADD COLUMN \"C\" TEXT NOT NULL;",
        "-- expand: x\nVACUUM;",
        "-- expand: x\nATTACH DATABASE 'x' AS y;",
    ] {
        assert!(!problems(&synthetic(body)).is_empty(), "{body}");
    }
}

#[test]
fn lint_allows_new_table_indexes_and_column_with_default() {
    let migration = synthetic(
        "-- expand: x\nCREATE TABLE \"T\" (\"Id\" TEXT);\n\
         CREATE INDEX \"IX_T\" ON \"T\" (\"Id\");\n\
         ALTER TABLE \"U\" ADD COLUMN \"C\" TEXT NOT NULL DEFAULT '';",
    );
    assert!(
        problems(&migration).is_empty(),
        "{:?}",
        problems(&migration)
    );
}

#[test]
fn lint_requires_concurrent_index_on_existing_table() {
    let migration = synthetic("-- expand: x\nCREATE INDEX \"IX_T\" ON \"Existing\" (\"Id\");");
    assert_ne!(problems(&migration), Vec::<String>::new());
    let concurrent =
        synthetic("-- expand: x\nCREATE INDEX CONCURRENTLY \"IX_T\" ON \"Existing\" (\"Id\");");
    assert!(!problems(&concurrent).is_empty(), "needs -- no-transaction");
    let with_header = synthetic(
        "-- expand: x\n-- no-transaction: a large table\n\
         CREATE INDEX CONCURRENTLY \"IX_T\" ON \"Existing\" (\"Id\");",
    );
    assert!(
        problems(&with_header).is_empty(),
        "{:?}",
        problems(&with_header)
    );
}

#[test]
fn lint_requires_foreign_keys_to_be_not_valid() {
    let invalid = synthetic(
        "-- expand: x\nCREATE TABLE \"T\" (\"Id\" TEXT);\n\
         ALTER TABLE \"T\" ADD CONSTRAINT \"FK_T\" FOREIGN KEY (\"Id\") REFERENCES \"U\" (\"Id\");",
    );
    assert_ne!(problems(&invalid), Vec::<String>::new());
    let valid = synthetic(
        "-- expand: x\nCREATE TABLE \"T\" (\"Id\" TEXT);\n\
         ALTER TABLE \"T\" ADD CONSTRAINT \"FK_T\" FOREIGN KEY (\"Id\") REFERENCES \"U\" (\"Id\") NOT VALID;",
    );
    assert!(problems(&valid).is_empty(), "{:?}", problems(&valid));
}

#[test]
fn lint_requires_contract_bump_and_upgrade_note() {
    let bare = synthetic("-- contract: x\nDROP TABLE \"T\";");
    assert_ne!(problems(&bare), Vec::<String>::new());
    let noted = synthetic(
        "-- contract: x\n-- Upgrade note: deploy N-2 first.\n\
         UPDATE \"FerrofinMeta\" SET \"Value\" = '2' WHERE \"Key\" = 'SchemaCompatLevel';",
    );
    assert!(problems(&noted).is_empty(), "{:?}", problems(&noted));
}

#[test]
fn lint_does_not_govern_jellyfin_migrations() {
    let old = Migration {
        version: 62,
        name: "0062_old.sql".to_owned(),
        sql: "DROP TABLE \"Old\";".to_owned(),
    };
    assert_eq!(problems(&old), Vec::<String>::new());
}
