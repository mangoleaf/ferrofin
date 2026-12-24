//! SQL boundary ratchet.
//!
//! Statement calls (`sqlx::query…`, and `sql::query…` of the statement type in
//! `ferrofin_db::sql`) are allowed without limit only where querying *is* the
//! job: `ferrofin-db` itself, `*_repository.rs` modules, `translate_query.rs`,
//! and the designated persistence/count services. Every other file carries a
//! checked-in ceiling equal to its current call count. The test fails when a
//! file exceeds its ceiling (new SQL belongs in a repository/persistence
//! module), when a new file grows SQL, and when a file drops below its ceiling
//! (lower the ceiling in the same commit — that's the ratchet).
//!
//! The calls are counted by their path, so no file imports a constructor by
//! name.
//!
//! A second test lists the statements that may bind their `LIMIT`
//! ([`BOUND_LIMITS`]): every other statement writes its page size into its
//! text.
//!
//! A third keeps SQLite's handles in `ferrofin-db`: the other crates run
//! statements through `ferrofin_db::sql`, and only the tests of
//! [`SQLITE_ONLY`] reach sqlx's.
//!
//! A fourth keeps `begin()` for reads on the reader pool: a write transaction
//! begins with `begin_write()`.

use std::path::{Path, PathBuf};

/// Files where raw SQL is the module's job — no ceiling.
fn is_exempt(rel: &str) -> bool {
    rel.starts_with("crates/ferrofin-db/src/")
        || rel.ends_with("_repository.rs")
        || rel.ends_with("/translate_query.rs")
        || rel.ends_with("/item_persistence_service.rs")
        // The one-shot ports of Jellyfin 12.0's data routines: raw SQL is the
        // module's job, like the persistence service it sits beside.
        || rel.ends_with("/adoption_repairs.rs")
        || rel.ends_with("/item_count_service.rs")
        || rel.ends_with("/user_data_manager.rs")
        // The BaseItems.Data write-through sync — persistence is its job.
        || rel.ends_with("/item_data.rs")
}

/// The paths statements are made by. Each is the start of `query`, `query_as`
/// and `query_scalar`, whatever the path before it (`ferrofin_db::sql::query`).
const STATEMENT_CALLS: &[&str] = &["sqlx::query", "sql::query"];

/// How many statement calls `source` holds.
fn statement_calls(source: &str) -> usize {
    STATEMENT_CALLS
        .iter()
        .map(|call| source.matches(call).count())
        .sum()
}

/// Whether `source` imports a statement constructor, everything beside it, or
/// its module under another name, so that calls would carry no path to count.
fn imports_a_constructor(source: &str) -> bool {
    let is_use = |line: &str| {
        let line = line.trim_start();
        line.starts_with("use ") || (line.starts_with("pub") && line.contains(" use "))
    };
    source.split(';').any(|statement| {
        let Some(at) = statement.lines().position(is_use) else {
            return false;
        };
        let tree = statement.lines().skip(at).collect::<Vec<_>>().join(" ");
        let names: Vec<&str> = tree
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '*'))
            .collect();
        let mentions = |any: &[&str]| names.iter().any(|name| any.contains(name));
        let renamed = ["sql as ", "sqlx as ", "self as "];
        mentions(&["sql", "sqlx"])
            && (renamed.iter().any(|module| tree.contains(module))
                || mentions(&["query", "query_as", "query_scalar", "*"]))
    })
}

/// Current statement-call ceilings, per workspace-relative file.
/// Only lower these (in the same commit as the cleanup); never raise them.
const CEILINGS: &[(&str, usize)] = &[
    ("crates/ferrofin-core/src/activity_manager.rs", 5),
    ("crates/ferrofin-core/src/api_key_manager.rs", 3),
    ("crates/ferrofin-core/src/authorization_context.rs", 6),
    ("crates/ferrofin-core/src/collection_manager.rs", 9),
    ("crates/ferrofin-core/src/device_manager.rs", 8),
    (
        "crates/ferrofin-core/src/display_preferences_manager.rs",
        11,
    ),
    ("crates/ferrofin-core/src/dto_service.rs", 10),
    ("crates/ferrofin-core/src/library_manager.rs", 8),
    ("crates/ferrofin-core/src/library_scan.rs", 24),
    ("crates/ferrofin-core/src/linked_children_service.rs", 9),
    ("crates/ferrofin-core/src/lyric_manager.rs", 1),
    ("crates/ferrofin-core/src/media_segment_manager.rs", 5),
    ("crates/ferrofin-core/src/media_source_manager.rs", 1),
    ("crates/ferrofin-core/src/music_manager.rs", 1),
    ("crates/ferrofin-core/src/next_up_service.rs", 3),
    ("crates/ferrofin-core/src/playback_metrics.rs", 4),
    ("crates/ferrofin-core/src/scheduled_tasks/library.rs", 15),
    ("crates/ferrofin-core/src/scheduled_tasks/maintenance.rs", 4),
    ("crates/ferrofin-core/src/session_manager.rs", 1),
    ("crates/ferrofin-core/src/session_manager/tests.rs", 5),
    ("crates/ferrofin-core/src/subtitle_manager.rs", 1),
    ("crates/ferrofin-core/src/test_support.rs", 8),
    ("crates/ferrofin-core/src/trickplay_manager.rs", 7),
    ("crates/ferrofin-core/src/user_entity_ext.rs", 11),
    ("crates/ferrofin-core/src/user_manager.rs", 20),
    ("crates/ferrofin-core/src/virtual_folder_manager.rs", 4),
    ("crates/ferrofin-livetv/src/manager.rs", 7),
];

/// Collects every `.rs` file under `dir`, recursively.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every `.rs` file under `dir` (`src`, or everything for `""`) of each crate of
/// `crates/` and `apps/`, with the workspace root they are relative to.
fn rust_files_of_crates(dir: &str) -> (PathBuf, Vec<PathBuf>) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for group in ["crates", "apps"] {
        let Ok(entries) = std::fs::read_dir(root.join(group)) else {
            continue;
        };
        for entry in entries.flatten() {
            rust_files(&entry.path().join(dir), &mut files);
        }
    }
    assert!(!files.is_empty(), "workspace walk found no source files");
    (root, files)
}

#[test]
fn sql_stays_behind_the_repository_boundary() {
    let (root, files) = rust_files_of_crates("src");

    let mut violations = Vec::new();
    for path in files {
        let rel = path.trim_prefix(&root).to_string_lossy().replace('\\', "/");
        let source = std::fs::read_to_string(&path).unwrap_or_default();
        if imports_a_constructor(&source) {
            violations.push(format!(
                "{rel}: imports a statement constructor by name; call it by path (`sql::query`)"
            ));
        }
        if is_exempt(&rel) {
            continue;
        }
        let count = statement_calls(&source);
        let ceiling = CEILINGS.iter().find(|(f, _)| *f == rel).map(|&(_, c)| c);
        match ceiling {
            None if count > 0 => violations.push(format!(
                "{rel}: {count} statement call(s) in a file outside the SQL boundary"
            )),
            Some(c) if count > c => {
                violations.push(format!("{rel}: {count} statement call(s), ceiling is {c}"));
            }
            Some(c) if count < c => violations.push(format!(
                "{rel}: {count} statement call(s), below its ceiling of {c} — \
                 lower the ceiling in CEILINGS to {count} in this same commit"
            )),
            _ => {}
        }
    }

    assert!(
        violations.is_empty(),
        "SQL boundary ratchet violated:\n  {}\n\n\
         Rule: new SQL goes in a repository/persistence module (ferrofin-db, \
         *_repository.rs, translate_query.rs, item_persistence_service.rs, \
         item_count_service.rs, user_data_manager.rs), not in managers/handlers. \
         Ceilings in crates/ferrofin-db/tests/sql_boundary.rs only ratchet down: \
         when you remove SQL from a file, lower its ceiling in the same commit; \
         never raise one.",
        violations.join("\n  ")
    );
}

/// A call through either path is counted, and an import that would hide one
/// is found.
#[test]
fn statement_calls_are_counted_by_either_path() {
    for (source, calls) in [
        (r#"sqlx::query("SELECT 1")"#, 1),
        ("sqlx::query_as::<_, Row>(SQL)", 1),
        (r#"sql::query("SELECT 1")"#, 1),
        ("sql::query_as::<Row>(SQL)", 1),
        ("ferrofin_db::sql::query_scalar::<i64>(SQL)", 1),
        ("crate::sql::query(sql::AssertSqlSafe(sql))", 1),
        ("qb.build_query_as::<Row>()", 0),
        ("request.query(&params)", 0),
    ] {
        assert_eq!(statement_calls(source), calls, "{source}");
    }
    for (source, imports) in [
        ("use ferrofin_db::sql::query;", true),
        ("use ferrofin_db::sql::query as q;", true),
        (
            "use ferrofin_db::{\n    Database,\n    sql::{AssertSqlSafe, query_as},\n};",
            true,
        ),
        ("    pub(crate) use sqlx::query_scalar;", true),
        ("use ferrofin_db::sql::*;", true),
        ("use ferrofin_db::sql as db;", true),
        ("use ferrofin_db::sql::{self as db};", true),
        ("use sqlx as s;", true),
        ("use ferrofin_db::sql;", false),
        (
            "use ferrofin_db::sql::{self, AssertSqlSafe, Executor};",
            false,
        ),
        ("use ferrofin_db::sql::{self, QueryBuilder};", false),
        ("use sqlx::Row as _;", false),
        ("use crate::translate_query::build_query;", false),
        ("let x = 1; // callers use a sql query\nfoo();", false),
        (
            "use axum::extract::Query;\nlet sql = query(&params);",
            false,
        ),
    ] {
        assert_eq!(imports_a_constructor(source), imports, "{source}");
    }
}

/// The statements that bind their `LIMIT`, as occurrences per
/// workspace-relative file. Each has one fixed shape and plans the same with
/// a literal count in its place. A file's count takes in its test module.
const BOUND_LIMITS: &[(&str, usize)] = &[
    // Keyset loops of the boot repairs.
    ("crates/ferrofin-core/src/adoption_repairs.rs", 2),
    // Keyset loops of the clean-name and sort-name backfills.
    ("crates/ferrofin-core/src/item_persistence_service.rs", 6),
    // Next Up's series keys.
    ("crates/ferrofin-core/src/next_up_service.rs", 1),
    // The similar-items scores.
    ("crates/ferrofin-core/src/similar_items_repository.rs", 1),
    // The trickplay list.
    ("crates/ferrofin-core/src/trickplay_manager.rs", 1),
    // The planner-stability test's own statement.
    ("crates/ferrofin-db/src/sqlite_plans.rs", 1),
];

/// How many times `source` binds a `LIMIT`: a `LIMIT ?` or `LIMIT $n` in SQL
/// text, or a pushed string ending in `LIMIT` whose next call is `push_bind`.
/// Read without whitespace or comment lines, so a call chain split over lines
/// counts; in capitals only, as the SQL here is written (`limit?` is Rust).
/// It knows the ways the builders here write one, and proves nothing about
/// another way.
fn bound_limits(source: &str) -> usize {
    let code: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect();
    let pushed = code
        .match_indices("LIMIT\"")
        .filter(|(at, hit)| {
            // The string's end (a raw string's `#`s, a wrapped argument's
            // comma), the call's `)`, then the next call's name.
            let rest = code[at + hit.len()..]
                .trim_start_matches('#')
                .trim_start_matches(',');
            rest.strip_prefix(')')
                .and_then(|next| next.split('(').next())
                .is_some_and(|callee| callee.ends_with(".push_bind"))
        })
        .count();
    code.matches("LIMIT?").count() + code.matches("LIMIT$").count() + pushed
}

/// The planner reads no bound value (`sqlite_plans`), so a statement that
/// binds its `LIMIT` is planned with the count unknown: the item query picked
/// another index in 2,014 of 150,080 shapes. A statement built from a caller's
/// filter writes the count into its text.
#[test]
fn a_limit_is_bound_only_where_listed() {
    // The ways the builders write one, and the literal form beside each.
    for (source, bound) in [
        (r#"qb.push(" LIMIT ").push_bind(n);"#, 1),
        ("qb.push(\" LIMIT \");\n    qb.push_bind(n);", 1),
        (
            "qb.push(\n    r#\" ORDER BY \"Id\" LIMIT \"#,\n).push_bind(n);",
            1,
        ),
        (r#"sql.push_str(" LIMIT ?");"#, 1),
        (r#"const Q: &str = "SELECT 1 LIMIT ?4";"#, 1),
        (r#"sqlx::query("SELECT 1 LIMIT $1")"#, 1),
        (
            r#"qb.push(" LIMIT ").push(n).push(" OFFSET ").push_bind(o);"#,
            0,
        ),
        ("qb.push(\" LIMIT \");\n    qb.push(n);", 0),
        (r#"format!("LIMIT {limit} OFFSET ?")"#, 0),
        ("// qb.push(\" LIMIT ?\")", 0),
        ("let limit = filter.limit?;", 0),
    ] {
        assert_eq!(bound_limits(source), bound, "{source}");
    }

    let (root, files) = rust_files_of_crates("src");
    let mut counts: Vec<(String, usize)> = files
        .iter()
        .map(|path| {
            let rel = path.trim_prefix(&root).to_string_lossy().replace('\\', "/");
            let count = std::fs::read_to_string(path).map_or(0, |s| bound_limits(&s));
            (rel, count)
        })
        .collect();
    // A listed file that is gone still has to leave the list.
    for (listed, _) in BOUND_LIMITS {
        if !counts.iter().any(|(rel, _)| rel == listed) {
            counts.push(((*listed).to_owned(), 0));
        }
    }
    let violations: Vec<String> = counts
        .iter()
        .filter_map(|(rel, count)| {
            let listed = BOUND_LIMITS
                .iter()
                .find(|(f, _)| f == rel)
                .map_or(0, |&(_, c)| c);
            (*count != listed).then(|| format!("{rel}: {count} bound LIMIT(s), {listed} listed"))
        })
        .collect();
    assert!(
        violations.is_empty(),
        "bound LIMITs changed:\n  {}\n\n\
         Rule: write a page size into the statement and bind only the OFFSET, \
         as `append_paging` in translate_query.rs does (`qb.push(\" LIMIT \").push(n)`). \
         More bound than listed: a statement of one fixed shape may bind its \
         LIMIT once EXPLAIN QUERY PLAN shows the same plan with a literal count; \
         then raise its file's entry in BOUND_LIMITS in \
         crates/ferrofin-db/tests/sql_boundary.rs (a `LIMIT ?` in a string of \
         a test module under src/ counts too). Fewer bound than listed: lower \
         or remove the entry in this same commit.",
        violations.join("\n  ")
    );
}

/// What another crate may name of sqlx: the error a statement gives, and the
/// derive that reads a row. (`#[sqlx(…)]`, its attribute, is no path.)
const SQLX_ANYWHERE: &[&str] = &["Error", "FromRow"];

/// The ways `ferrofin-db` hands out one of sqlx's handles.
const HANDED_OUT: &[&str] = &[
    "sqlite_pool()",
    "sqlite_writer()",
    "Pool::Sqlite",
    "Conn::Sqlite",
    "Handle::Sqlite",
    "Row::Sqlite",
    "Pool::Postgres",
    "Conn::Postgres",
    "Handle::Postgres",
    "Row::Postgres",
];

/// The files outside `ferrofin-db` that may reach sqlx's SQLite handles, and why
/// SQLite is what each one tests.
const SQLITE_ONLY: &[(&str, &str)] = &[
    (
        "apps/ferrofin-server/tests/postgres_database_copy.rs",
        "compares SQLite files row by row and holds up a copy from another session",
    ),
    (
        "apps/ferrofin-server/tests/export_jellyfin.rs",
        "makes the SQLite files the export reads and opens the ones it writes",
    ),
    (
        "apps/ferrofin-server/tests/scan_change_detection.rs",
        "lists the tables and columns to audit in sqlite_master",
    ),
    (
        "crates/ferrofin-core/tests/by_name_count_statements.rs",
        "reads EXPLAIN QUERY PLAN",
    ),
    (
        "crates/ferrofin-core/tests/item_metadata_filters.rs",
        "turns PRAGMA foreign_keys off to seed a dangling parent",
    ),
    (
        "crates/ferrofin-core/tests/item_repository.rs",
        "reads EXPLAIN QUERY PLAN",
    ),
    (
        "crates/ferrofin-core/tests/library_scan_change_detection.rs",
        "lists the tables to audit in sqlite_master",
    ),
    (
        "crates/ferrofin-core/tests/next_up_query_plan.rs",
        "reads EXPLAIN QUERY PLAN",
    ),
    (
        "crates/ferrofin-core/tests/virtual_seasons.rs",
        "reads PRAGMA foreign_key_check",
    ),
];

/// The lines of `source` that reach sqlx's SQLite handles: they name anything of
/// sqlx but [`SQLX_ANYWHERE`], rename it, or take a handle `ferrofin-db` hands
/// out. A comment line is not read, nor a path that starts a string, as the
/// `"sqlx::query"` target of sqlx's log events does.
fn reaches_sqlite(source: &str) -> Vec<(usize, &str)> {
    let names_sqlx = |line: &str| {
        line.match_indices("sqlx").any(|(at, word)| {
            let part_of_a_word = |c: char| c.is_alphanumeric() || c == '_';
            if line[..at].ends_with(|c| part_of_a_word(c) || c == '"') {
                return false;
            }
            let rest = &line[at + word.len()..];
            rest.strip_prefix("::").map_or_else(
                || rest.trim_start().starts_with("as "),
                |path| {
                    let name = path.split(|c| !part_of_a_word(c)).next();
                    !name.is_some_and(|name| SQLX_ANYWHERE.contains(&name))
                },
            )
        })
    };
    source
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim()))
        .filter(|(_, line)| !line.starts_with("//"))
        .filter(|(_, line)| names_sqlx(line) || HANDED_OUT.iter().any(|way| line.contains(way)))
        .collect()
}

/// The lines of `source` that begin a transaction with `begin()` on anything but
/// the reader pool (`db.pool()`) or a transaction, known by its name, where it is
/// a savepoint (`tx.begin()`), a call chain split over lines included.
fn begins_deferred(source: &str) -> Vec<usize> {
    source
        .match_indices(".begin()")
        .map(|(at, _)| &source[..at])
        .filter(|before| {
            let on = before.trim_end();
            !on.ends_with("pool()") && !on.ends_with(" tx")
        })
        .filter(|before| {
            let line = before.rsplit('\n').next().unwrap_or_default();
            !line.trim_start().starts_with("//")
        })
        .map(|before| before.matches('\n').count() + 1)
        .collect()
}

/// A write transaction holds the write lock from its start, whichever writer
/// opens it: one that takes it later fails when another process wrote after its
/// first read ([`ferrofin_db::Database::writer`]).
#[test]
fn write_transactions_take_the_lock_first() {
    for (source, deferred) in [
        ("let mut tx = db.writer().begin().await?;", true),
        (
            "let mut tx = self\n    .db\n    .writer()\n    .begin()\n    .await?;",
            true,
        ),
        ("let mut tx = pool.begin().await?;", true),
        ("let mut tx = db.writer().begin_write().await?;", false),
        ("let mut tx = db.pool().begin().await?;", false),
        ("let mut savepoint = tx.begin().await?;", false),
        ("// `.begin()` would be deferred", false),
    ] {
        assert_eq!(!begins_deferred(source).is_empty(), deferred, "{source}");
    }

    let (root, files) = rust_files_of_crates("");
    let violations: Vec<String> = files
        .iter()
        .map(|path| {
            (
                path,
                path.trim_prefix(&root).to_string_lossy().replace('\\', "/"),
            )
        })
        // Where both are defined, and the tests of them.
        .filter(|(_, rel)| {
            rel != "crates/ferrofin-db/src/sql.rs" && !rel.starts_with("crates/ferrofin-db/tests/")
        })
        .flat_map(|(path, rel)| {
            let source = std::fs::read_to_string(path).unwrap_or_default();
            begins_deferred(&source)
                .into_iter()
                .map(move |line| format!("{rel}:{line}"))
        })
        .collect();
    assert!(
        violations.is_empty(),
        "transactions begun with `begin()`:\n  {}\n\n\
         Rule: a transaction that writes begins with `db.writer().begin_write()`, \
         which holds the write lock from its start. `begin()` is for reads that \
         must see the same rows, on the reader pool: `db.pool().begin()`, where \
         PostgreSQL refuses a write, and for a savepoint in an open transaction: \
         `tx.begin()`.",
        violations.join("\n  ")
    );
}

/// PostgreSQL support rests on this: a statement on sqlx's own handle runs on
/// SQLite alone, and no compiler says so.
#[test]
fn sqlite_handles_stay_in_ferrofin_db() {
    for (source, reaches) in [
        (r#"sqlx::query("SELECT 1")"#, true),
        ("let n: i64 = sqlx::query_scalar(SQL)", true),
        ("sqlx::raw_sql(SCRIPT)", true),
        ("let mut qb = sqlx::QueryBuilder::new(SQL);", true),
        ("use sqlx::SqlitePool;", true),
        ("fn read(pool: &sqlx::SqlitePool) {}", true),
        ("fn read(conn: &mut sqlx::SqliteConnection) {}", true),
        ("fn read(tx: &mut sqlx::Transaction<'_, Db>) {}", true),
        ("use sqlx::{Error, Sqlite};", true),
        ("use sqlx as db;", true),
        ("use ::sqlx::*;", true),
        ("let raw = db.sqlite_pool()?;", true),
        ("let sql::Pool::Sqlite(raw) = db.pool();", true),
        (
            "let sql::Handle::SqlitePool(raw) = db.pool().handle();",
            true,
        ),
        ("Err(sqlx::Error::RowNotFound)", false),
        ("#[derive(Debug, sqlx::FromRow)]", false),
        ("#[sqlx(rename_all = \"PascalCase\")]", false),
        ("// the old `sqlx::query` form", false),
        (r#"event.metadata().target() == "sqlx::query""#, false),
        (r#"EnvFilter::new("warn,sqlx=off")"#, false),
        (r#"sql::query("DELETE FROM _sqlx_migrations")"#, false),
        ("fn read(pool: &sql::Pool) {}", false),
    ] {
        assert_eq!(!reaches_sqlite(source).is_empty(), reaches, "{source}");
    }

    let (root, files) = rust_files_of_crates("");
    let mut listed: Vec<&str> = SQLITE_ONLY.iter().map(|&(file, _)| file).collect();
    let mut violations = Vec::new();
    for path in files {
        let rel = path.trim_prefix(&root).to_string_lossy().replace('\\', "/");
        if rel.starts_with("crates/ferrofin-db/") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap_or_default();
        let found = reaches_sqlite(&source);
        if SQLITE_ONLY.iter().any(|&(file, _)| file == rel) {
            listed.retain(|file| *file != rel || found.is_empty());
        } else {
            violations.extend(
                found
                    .iter()
                    .map(|(line, code)| format!("{rel}:{line}: {code}")),
            );
        }
    }
    violations.extend(
        listed
            .iter()
            .map(|file| format!("{file}: in SQLITE_ONLY, but reaches no SQLite handle; remove it")),
    );
    assert!(
        violations.is_empty(),
        "SQLite handles outside ferrofin-db:\n  {}\n\n\
         Rule: outside ferrofin-db, statements go through `ferrofin_db::sql` \
         (`sql::query`, `sql::Pool`, `sql::Conn`, `sql::Tx`), which runs on every \
         backend. Of sqlx, only `sqlx::Error` and `sqlx::FromRow` may be named, by \
         path. A test of SQLite itself (PRAGMA, EXPLAIN QUERY PLAN, sqlite_master) \
         reaches sqlx through `Database::sqlite_pool` and is listed with its reason \
         in SQLITE_ONLY in crates/ferrofin-db/tests/sql_boundary.rs.",
        violations.join("\n  ")
    );
}
