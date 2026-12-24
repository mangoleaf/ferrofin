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

/// Every `.rs` file under a `src/` of `crates/` and `apps/`, with the
/// workspace root they are relative to.
fn source_files() -> (PathBuf, Vec<PathBuf>) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for group in ["crates", "apps"] {
        let Ok(entries) = std::fs::read_dir(root.join(group)) else {
            continue;
        };
        for entry in entries.flatten() {
            rust_files(&entry.path().join("src"), &mut files);
        }
    }
    assert!(!files.is_empty(), "workspace walk found no source files");
    (root, files)
}

#[test]
fn sql_stays_behind_the_repository_boundary() {
    let (root, files) = source_files();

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

    let (root, files) = source_files();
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
