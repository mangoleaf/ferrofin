//! `HA-13`: the HA migrations are expand/contract.
//!
//! The design (`docs/investigations/postgres-ha-state-design.md`, section 5.4)
//! makes this a static check of the SQL text, so it runs on both backends and
//! needs no database:
//!
//! 1. every HA migration declares `-- expand:` or `-- contract:` in its first
//!    line;
//! 2. an expand migration uses no destructive statement (a drop, a rename, a
//!    table rebuild, a non-widening type change, `SET NOT NULL`, a column
//!    added `NOT NULL` without a default, `VACUUM`, `ATTACH`, destructive DML);
//! 3. indexes stay transactional: `CONCURRENTLY`/`-- no-transaction` are
//!    refused because `migration_versions` runs every migration in a
//!    transaction, and an index on an existing table is refused;
//! 4. an added foreign key is `NOT VALID` (validated later);
//! 5. a contract migration raises `SchemaCompatLevel` with a numeric UPDATE to a
//!    higher value and carries an explicit upgrade note.
//!
//! Both chains are checked from the HA series (0066) on. The Jellyfin-owned
//! chain before it predates the convention (recorded in the phase 5 notes).

use std::collections::HashSet;
use std::path::Path;

/// The first migration the lint governs: the HA series starts at 0066.
const FIRST_HA_MIGRATION: u32 = 66;

/// The seeded compatibility level before any contract migration.
const INITIAL_COMPAT_LEVEL: i64 = 1;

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

/// Splits text into SQL statements at semicolons outside quotes.
fn split_statements(body: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut single = false;
    let mut double = false;
    for ch in body.chars() {
        match ch {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            ';' if !single && !double => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    statements.push(trimmed.to_owned());
                }
                current.clear();
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        statements.push(trimmed.to_owned());
    }
    statements
}

/// The SQL statements with `--` comment lines removed.
fn statements(sql: &str) -> Vec<String> {
    let body = sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    split_statements(&body)
}

/// The tables a migration creates, including `CREATE TABLE IF NOT EXISTS`.
fn created_tables(statements: &[String]) -> HashSet<String> {
    let mut tables = HashSet::new();
    for statement in statements {
        let Some(rest) = statement.strip_prefix("CREATE TABLE ") else {
            continue;
        };
        let rest = rest.trim_start();
        let rest = rest
            .strip_prefix("IF NOT EXISTS ")
            .map_or(rest, str::trim_start);
        let rest = rest.strip_prefix('"').unwrap_or(rest);
        let name = rest
            .split(|c: char| c == '"' || c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("");
        if !name.is_empty() {
            tables.insert(name.to_lowercase());
        }
    }
    tables
}

/// The table an index statement targets, if it creates one.
fn index_target(statement: &str) -> Option<(String, bool)> {
    let rest = statement
        .strip_prefix("CREATE INDEX ")
        .or_else(|| statement.strip_prefix("CREATE UNIQUE INDEX "))?;
    let concurrently = rest.trim_start().starts_with("CONCURRENTLY ");
    let rest = rest.trim_start();
    let rest = rest
        .strip_prefix("CONCURRENTLY ")
        .map_or(rest, str::trim_start);
    let rest = rest
        .strip_prefix("IF NOT EXISTS ")
        .map_or(rest, str::trim_start);
    let rest = rest.strip_prefix('"').unwrap_or(rest);
    let _index = rest
        .split(|c: char| c == '"' || c.is_whitespace() || c == '(')
        .next()?;
    let table_start = statement.find(" ON ")? + " ON ".len();
    let table = statement[table_start..].trim_start();
    let table = table.strip_prefix('"').unwrap_or(table);
    let table = table
        .split(|c: char| c == '"' || c.is_whitespace() || c == '(')
        .next()?;
    Some((table.to_lowercase(), concurrently))
}

/// Whether a target column type is a statically recognised widening.
fn is_widening_type(target: &str) -> bool {
    matches!(target, "BIGINT" | "TEXT" | "DOUBLE PRECISION")
}

/// The `Value` numeric assignment from a `FerrofinMeta` update statement.
fn schema_compat_update(statement: &str) -> Option<Result<i64, String>> {
    let contains = |needle: &str| statement.contains(needle);
    if !contains("UPDATE \"FERROFINMETA\"") || !contains("SCHEMACOMPATLEVEL") {
        return None;
    }
    let Some(value_at) = statement.find("\"VALUE\"") else {
        return Some(Err(
            "contract UPDATE sets SchemaCompatLevel without \"Value\"".to_owned(),
        ));
    };
    let tail = &statement[value_at + "\"VALUE\"".len()..];
    let Some(equals) = tail.find('=') else {
        return Some(Err("contract UPDATE has no `Value =` assignment".to_owned()));
    };
    let raw = tail[equals + 1..]
        .trim_start()
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .next()
        .unwrap_or("")
        .trim_matches('\'')
        .trim_matches('"');
    match raw.parse::<i64>() {
        Ok(level) => Some(Ok(level)),
        Err(_) => Some(Err(format!(
            "contract UPDATE's SchemaCompatLevel value `{raw}` is not numeric"
        ))),
    }
}

/// Parses `ALTER TABLE ... ALTER COLUMN ... TYPE <type>` targets.
fn altered_types(statement: &str) -> Vec<String> {
    let mut types = Vec::new();
    let mut rest = statement;
    while let Some(at) = rest.find("ALTER COLUMN ") {
        rest = &rest[at + "ALTER COLUMN ".len()..];
        let Some(type_at) = rest.find(" TYPE ") else {
            continue;
        };
        let tail = rest[type_at + " TYPE ".len()..].trim_start();
        let mut ty = String::new();
        let mut parens = 0_u32;
        for ch in tail.chars() {
            match ch {
                '(' => {
                    parens += 1;
                    ty.push(ch);
                }
                ')' => {
                    parens = parens.saturating_sub(1);
                    ty.push(ch);
                }
                ch if parens == 0 && (ch.is_whitespace() || ch == ',' || ch == ';') => break,
                ch => ty.push(ch),
            }
        }
        if !ty.is_empty() {
            types.push(ty.to_uppercase());
        }
        rest = &rest[type_at + " TYPE ".len()..];
    }
    types
}

/// The checks one migration fails.
#[allow(clippy::too_many_lines)] // one table of independent statement rules
fn problems(migration: &Migration, previous_level: i64) -> Vec<String> {
    if migration.version < FIRST_HA_MIGRATION {
        return Vec::new();
    }
    let mut problems = Vec::new();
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
    if migration.sql.contains("-- no-transaction") {
        problems.push(
            "`-- no-transaction` is forbidden: migration_versions runs every migration in a transaction"
                .to_owned(),
        );
    }
    let statements: Vec<String> = statements(&migration.sql)
        .into_iter()
        .map(|statement| {
            statement
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_uppercase()
        })
        .collect();
    let new_tables = created_tables(&statements);

    if expand {
        for statement in &statements {
            let starts = |prefix: &str| statement.starts_with(prefix);
            if [
                "DROP TABLE ",
                "DROP INDEX ",
                "TRUNCATE ",
                "VACUUM",
                "ATTACH ",
                "DELETE FROM ",
                "UPDATE ",
            ]
            .iter()
            .any(|prefix| starts(prefix))
                || statement.contains(" DROP COLUMN ")
                || statement.contains(" DROP CONSTRAINT ")
                || statement.contains(" RENAME ")
                || statement.contains(" RENAME COLUMN ")
            {
                problems.push(format!(
                    "expand migration contains destructive statement: {statement}"
                ));
            }
            if starts("INSERT ") && !statement.contains("\"FERROFINMETA\"") {
                problems.push(format!(
                    "expand migration inserts outside the FerrofinMeta seed: {statement}"
                ));
            }
            if statement.contains("SET NOT NULL") {
                problems.push("expand migration sets NOT NULL on an existing column".to_owned());
            }
            for target in altered_types(statement) {
                if !is_widening_type(&target) {
                    problems.push(format!(
                        "expand migration changes a column to non-widening type `{target}`"
                    ));
                }
            }
            if statement.contains("ADD COLUMN")
                && statement.contains("NOT NULL")
                && !statement.contains("DEFAULT")
            {
                problems
                    .push("expand migration adds a NOT NULL column without a default".to_owned());
            }
            if let Some((table, concurrently)) = index_target(statement) {
                if concurrently {
                    problems.push(format!(
                        "CONCURRENTLY index on `{table}` is forbidden in a transactional migration"
                    ));
                }
                if !new_tables.contains(&table) {
                    problems.push(format!(
                        "CREATE INDEX on existing table `{table}` cannot run in this migration model"
                    ));
                }
            }
            if statement.contains("FOREIGN KEY")
                && statement.contains("ADD CONSTRAINT")
                && !statement.contains("NOT VALID")
            {
                problems.push("an added foreign key is not NOT VALID".to_owned());
            }
        }
    } else {
        let mut level_update = None;
        let mut level_error = None;
        for statement in &statements {
            if let Some(update) = schema_compat_update(statement) {
                match update {
                    Ok(level) => level_update = Some(level),
                    Err(error) => level_error = Some(error),
                }
            }
        }
        if let Some(error) = level_error {
            problems.push(error);
        } else {
            match level_update {
                Some(level) if level > previous_level => {}
                Some(level) => problems.push(format!(
                    "contract migration sets SchemaCompatLevel to {level}, not above {previous_level}"
                )),
                None => problems.push(
                    "contract migration does not UPDATE FerrofinMeta.SchemaCompatLevel".to_owned(),
                ),
            }
        }
        let has_upgrade_note = migration.sql.lines().any(|line| {
            let line = line.trim_start().to_lowercase();
            line.starts_with("-- upgrade")
        });
        if !has_upgrade_note {
            problems.push("contract migration has no `-- upgrade` note".to_owned());
        }
    }
    problems
}

/// The compatibility level in effect just before `version` in `migrations`.
fn compatibility_level_before(migrations: &[Migration], version: u32) -> i64 {
    let mut level = INITIAL_COMPAT_LEVEL;
    for migration in migrations.iter().filter(|m| m.version < version) {
        let statements: Vec<String> = statements(&migration.sql)
            .into_iter()
            .map(|statement| {
                statement
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_uppercase()
            })
            .collect();
        for statement in &statements {
            if let Some(Ok(next)) = schema_compat_update(statement) {
                level = level.max(next);
            }
        }
    }
    level
}

#[test]
fn ha_13_migrations_are_expand_contract() {
    let failures: Vec<String> = ["migrations", "migrations-postgres"]
        .into_iter()
        .flat_map(|directory| {
            let migrations = migrations_in(directory);
            migrations
                .iter()
                .flat_map(|migration| {
                    problems(
                        migration,
                        compatibility_level_before(&migrations, migration.version),
                    )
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
    let _ = &FIRST_HA_MIGRATION;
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
        problems(&synthetic("CREATE TABLE \"T\" (\"Id\" TEXT);"), 1),
        Vec::<String>::new()
    );
}

#[test]
fn lint_refuses_destructive_expand_statements() {
    for body in [
        "-- expand: x\nDROP TABLE \"Old\";",
        "-- expand: x\nDROP INDEX \"IX_Old\";",
        "-- expand: x\nALTER TABLE \"T\" DROP CONSTRAINT \"FK_T\";",
        "-- expand: x\nALTER TABLE \"T\" DROP COLUMN \"C\";",
        "-- expand: x\nALTER TABLE \"T\" RENAME TO \"U\";",
        "-- expand: x\nALTER TABLE \"T\" RENAME COLUMN \"C\" TO \"D\";",
        "-- expand: x\nTRUNCATE \"T\";",
        "-- expand: x\nDELETE FROM \"T\";",
        "-- expand: x\nUPDATE \"T\" SET \"C\" = 1;",
        "-- expand: x\nALTER TABLE \"T\" ALTER COLUMN \"C\" SET NOT NULL;",
        "-- expand: x\nALTER TABLE \"T\" ADD COLUMN \"C\" TEXT NOT NULL;",
        "-- expand: x\nVACUUM;",
        "-- expand: x\nATTACH DATABASE 'x' AS y;",
    ] {
        assert_ne!(
            problems(&synthetic(body), 1),
            Vec::<String>::new(),
            "{body}"
        );
    }
}

#[test]
fn lint_refuses_non_widening_type_changes_everywhere() {
    for body in [
        "-- expand: x\nALTER TABLE \"T\" ALTER COLUMN \"C\" TYPE VARCHAR(10);",
        "-- expand: x\nALTER TABLE \"T\" ALTER COLUMN \"A\" TYPE BIGINT, \
         ALTER COLUMN \"B\" TYPE VARCHAR(10);",
        "-- expand: x\nALTER TABLE \"T\" ALTER COLUMN \"C\" TYPE INTEGER;",
    ] {
        assert_ne!(
            problems(&synthetic(body), 1),
            Vec::<String>::new(),
            "{body}"
        );
    }
    let widening = synthetic("-- expand: x\nALTER TABLE \"T\" ALTER COLUMN \"C\" TYPE BIGINT;");
    assert!(
        problems(&widening, 1).is_empty(),
        "{:?}",
        problems(&widening, 1)
    );
}

#[test]
fn lint_allows_new_table_indexes_and_column_with_default() {
    let migration = synthetic(
        "-- expand: x\nCREATE TABLE IF NOT EXISTS \"T\" (\"Id\" TEXT);\n\
         CREATE INDEX \"IX_T\" ON \"T\" (\"Id\");\n\
         ALTER TABLE \"U\" ADD COLUMN \"C\" TEXT NOT NULL DEFAULT '';",
    );
    assert!(
        problems(&migration, 1).is_empty(),
        "{:?}",
        problems(&migration, 1)
    );
}

#[test]
fn lint_refuses_indexes_that_cannot_run_in_the_transactional_model() {
    let existing = synthetic("-- expand: x\nCREATE INDEX \"IX_T\" ON \"Existing\" (\"Id\");");
    assert_ne!(problems(&existing, 1), Vec::<String>::new());
    let concurrent =
        synthetic("-- expand: x\nCREATE INDEX CONCURRENTLY \"IX_T\" ON \"Existing\" (\"Id\");");
    assert_ne!(problems(&concurrent, 1), Vec::<String>::new());
    let no_transaction = synthetic(
        "-- expand: x\n-- no-transaction: a large table\n\
         CREATE INDEX CONCURRENTLY \"IX_T\" ON \"T\" (\"Id\");",
    );
    assert_ne!(problems(&no_transaction, 1), Vec::<String>::new());
}

#[test]
fn lint_requires_foreign_keys_to_be_not_valid() {
    let invalid = synthetic(
        "-- expand: x\nCREATE TABLE \"T\" (\"Id\" TEXT);\n\
         ALTER TABLE \"T\" ADD CONSTRAINT \"FK_T\" FOREIGN KEY (\"Id\") REFERENCES \"U\" (\"Id\");",
    );
    assert_ne!(problems(&invalid, 1), Vec::<String>::new());
    let valid = synthetic(
        "-- expand: x\nCREATE TABLE \"T\" (\"Id\" TEXT);\n\
         ALTER TABLE \"T\" ADD CONSTRAINT \"FK_T\" FOREIGN KEY (\"Id\") REFERENCES \"U\" (\"Id\") NOT VALID;",
    );
    assert_eq!(problems(&valid, 1), Vec::<String>::new());
}

#[test]
fn lint_requires_contract_bump_and_upgrade_note() {
    let bare = synthetic("-- contract: x\nDROP TABLE \"T\";");
    assert_ne!(problems(&bare, 1), Vec::<String>::new());
    let not_higher = synthetic(
        "-- contract: x\n-- Upgrade: deploy N-2 first.\n\
         UPDATE \"FerrofinMeta\" SET \"Value\" = '1' WHERE \"Key\" = 'SchemaCompatLevel';",
    );
    assert_ne!(problems(&not_higher, 1), Vec::<String>::new());
    let not_numeric = synthetic(
        "-- contract: x\n-- Upgrade: deploy N-2 first.\n\
         UPDATE \"FerrofinMeta\" SET \"Value\" = 'two' WHERE \"Key\" = 'SchemaCompatLevel';",
    );
    assert_ne!(problems(&not_numeric, 1), Vec::<String>::new());
    let no_note = synthetic(
        "-- contract: x\n\
         UPDATE \"FerrofinMeta\" SET \"Value\" = '2' WHERE \"Key\" = 'SchemaCompatLevel';",
    );
    assert_ne!(problems(&no_note, 1), Vec::<String>::new());
    let noted = synthetic(
        "-- contract: x\n-- Upgrade note: deploy N-2 first.\n\
         UPDATE \"FerrofinMeta\" SET \"Value\" = '2' WHERE \"Key\" = 'SchemaCompatLevel';",
    );
    assert_eq!(problems(&noted, 1), Vec::<String>::new());
    assert_ne!(problems(&noted, 2), Vec::<String>::new());
}

#[test]
fn lint_does_not_govern_jellyfin_migrations() {
    let old = Migration {
        version: 62,
        name: "0062_old.sql".to_owned(),
        sql: "DROP TABLE \"Old\";".to_owned(),
    };
    assert_eq!(problems(&old, 1), Vec::<String>::new());
}
