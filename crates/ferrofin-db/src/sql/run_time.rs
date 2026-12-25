//! What a debug build does with a statement of the server's the first time it runs
//! on SQLite.
//!
//! No source has a text that is put together at run time, so the tests that run it
//! check it: here it has to have a text for PostgreSQL ([`render()`]). With
//! `FERROFIN_STATEMENT_LOG` set, each statement is also written to that directory,
//! with the types it binds and reads, for `tests/postgres_texts/run_time.rs` to have
//! PostgreSQL prepare it.

use std::any::type_name;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher as _};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use super::{BindKind, BindValue, Query, RenderError, render};

// A release build runs nothing of this file, and does not compile with it.
const _: () = assert!(cfg!(debug_assertions));

/// The literal texts PostgreSQL cannot run yet, each on a line of its own.
const PENDING: &str = include_str!("../../tests/data/postgres_pending.txt");

/// The functions whose statements it cannot run yet: `file function: reason`.
const PENDING_RUNS: &str = include_str!("../../tests/data/postgres_pending_runs.txt");

/// Where a statement was made, and the type its rows are read as, if they are not
/// read as [`Row`](super::Row)s.
#[derive(Clone, Copy, Hash)]
pub(super) struct Origin {
    file: &'static str,
    line: u32,
    result: Option<&'static str>,
}

impl Origin {
    /// The place that called the function this is called in.
    #[track_caller]
    pub(super) fn here() -> Self {
        let at = Location::caller();
        Self {
            file: at.file(),
            line: at.line(),
            result: None,
        }
    }

    pub(super) fn read_as<T>(self) -> Self {
        Self {
            result: Some(type_name::<T>()),
            ..self
        }
    }
}

/// Checks and logs `statement`, which is about to run on SQLite.
///
/// # Panics
/// When no rule makes PostgreSQL's text of it and it is on neither list, or when the
/// log cannot be written.
pub(super) fn check(statement: &Query<'_>) {
    static SEEN: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Mutex::default);

    if !is_the_servers(statement.origin.file) {
        return;
    }
    let key = key(statement);
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let is_new = seen.insert(key);
    drop(seen);
    if !is_new {
        return;
    }
    // On a thread of its own: some tests count what theirs allocates, and only the
    // first to run a statement would pay for this.
    let checked = std::thread::scope(|scope| scope.spawn(|| check_new(key, statement)).join());
    if let Err(error) = checked.expect("the check of a statement") {
        panic!("{error}");
    }
}

/// Logs a statement that has not run before in this process, then has it rendered.
fn check_new(key: u64, statement: &Query<'_>) -> Result<(), String> {
    static LOG: LazyLock<Option<PathBuf>> =
        LazyLock::new(|| std::env::var_os("FERROFIN_STATEMENT_LOG").map(PathBuf::from));

    let Origin { file, line, .. } = statement.origin;
    if let Some(dir) = &*LOG {
        log(dir, key, statement).map_err(|error| format!("FERROFIN_STATEMENT_LOG: {error}"))?;
    }
    if statement.on_postgres.is_none()
        && let Some(error) = refused(file, statement.sql.as_str())
        && !source(file).is_ok_and(|source| is_in_tests(&source, line))
    {
        return Err(format!(
            "{file}:{line}: {error}\nWrite the statement another way, or add a rule to \
             crates/ferrofin-db/src/sql/render/rules.rs."
        ));
    }
    Ok(())
}

/// Whether the code of `file` runs on PostgreSQL too: not that of a test, which the
/// names here tell, nor what repairs a database Jellyfin wrote.
fn is_the_servers(file: &str) -> bool {
    let others = ["tests.rs", "/tests/", "test_support", "adoption_repairs"];
    file.contains("/src/") && !others.iter().any(|name| file.contains(name))
}

fn source(file: &str) -> std::io::Result<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(file))
}

/// Whether a line of a source is in an item under `#[cfg(test)]`. `rustfmt` starts the
/// items of a file at the start of a line. After a text in a test that has such a line
/// too, the rest of the test counts as the server's.
fn is_in_tests(source: &str, line: u32) -> bool {
    const ITEMS: [&str; 11] = [
        "async ", "const ", "enum ", "fn ", "impl", "mod ", "pub", "static ", "struct ", "trait ",
        "use ",
    ];
    let (mut is_next, mut is_in) = (false, false);
    for line in source.lines().take(line as usize) {
        let is_item = ITEMS.iter().any(|item| line.starts_with(item))
            // The item under the attribute, whatever its first word is.
            || is_next && line.starts_with(|first: char| first.is_ascii_lowercase());
        if line == "#[cfg(test)]" {
            is_next = true;
        } else if is_item {
            is_in = std::mem::take(&mut is_next);
        }
    }
    is_in
}

/// The same number for the same statement in every process.
fn key(statement: &Query<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    statement.sql.as_str().hash(&mut hasher);
    statement.on_postgres.hash(&mut hasher);
    statement.origin.hash(&mut hasher);
    kinds(statement).for_each(|kind| kind.hash(&mut hasher));
    hasher.finish()
}

fn kinds(statement: &Query<'_>) -> impl Iterator<Item = BindKind> {
    let binds = &statement.binds;
    let binds = binds.inline.iter().flatten().chain(&binds.rest);
    binds.map(|bind| match bind {
        BindValue::Null(kind) => *kind,
        BindValue::Bool(_) => BindKind::Bool,
        BindValue::I32(_) => BindKind::I32,
        BindValue::I64(_) => BindKind::I64,
        BindValue::F64(_) => BindKind::F64,
        BindValue::Text(_) => BindKind::Text,
        BindValue::Bytes(_) => BindKind::Bytes,
    })
}

/// Writes the statement to a file of its own, which every process that runs it
/// calls the same.
fn log(dir: &Path, key: u64, statement: &Query<'_>) -> std::io::Result<()> {
    let path = dir.join(format!("{key:016x}.json"));
    if path.exists() {
        return Ok(());
    }
    let origin = statement.origin;
    let line = serde_json::json!({
        "file": origin.file,
        "line": origin.line,
        "sql": statement.sql.as_str(),
        "on_postgres": statement.on_postgres,
        "binds": kinds(statement).map(|kind| format!("{kind:?}")).collect::<Vec<_>>(),
        "result": origin.result,
    });
    std::fs::create_dir_all(dir)?;
    // A test's process can end while a task of it is still writing.
    let part = path.with_extension(std::process::id().to_string());
    std::fs::write(&part, line.to_string())?;
    std::fs::rename(part, path)
}

/// Why no rule makes PostgreSQL's text of `sql`, a statement made in `file`, unless
/// it is on a list.
fn refused(file: &str, sql: &str) -> Option<RenderError> {
    let error = render(sql).err()?;
    let (file, cause) = (format!("{file} "), format!(": {}", error.cause));
    let is_known = PENDING.lines().any(|line| line.trim_start() == error.sql)
        || PENDING_RUNS
            .lines()
            .any(|line| line.starts_with(&file) && line.ends_with(&cause));
    (!is_known).then_some(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql;

    #[test]
    fn a_statement_is_logged_once_with_its_types() {
        let dir = tempfile::tempdir().expect("a directory");
        let dir = dir.path().join("log");
        let text = "SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7";
        let made = || {
            let made = sql::query_scalar::<Option<i64>>(text).on_postgres("SELECT 1");
            made.bind(true)
                .bind(1_i32)
                .bind(None::<i64>)
                .bind(1.5)
                .bind("a")
                .bind(vec![1_u8])
                .bind(2_i64)
        };
        let line = line!() - 9;
        for _ in 0..2 {
            let statement = made().inner.inner;
            log(&dir, key(&statement), &statement).expect("logged");
        }
        let other = sql::query(text);
        log(&dir, key(&other), &other).expect("logged");

        let files = std::fs::read_dir(&dir).expect("the log");
        let mut logged: Vec<serde_json::Value> = files
            .map(|file| std::fs::read_to_string(file.expect("a file").path()).expect("a line"))
            .map(|line| serde_json::from_str(&line).expect("JSON"))
            .collect();
        logged.sort_by_key(|line| line["line"].as_u64());
        assert_eq!(logged.len(), 2);
        assert_eq!(
            logged[0],
            serde_json::json!({
                "file": file!(),
                "line": line,
                "sql": text,
                "on_postgres": "SELECT 1",
                "binds": ["Bool", "I32", "I64", "F64", "Text", "Bytes", "I64"],
                "result": "(core::option::Option<i64>,)",
            })
        );
        assert_eq!(logged[1]["result"], serde_json::Value::Null);
    }

    #[test]
    fn a_built_statement_says_where_it_was_built() {
        let mut builder = sql::QueryBuilder::new("SELECT ");
        builder.push_bind(1_i64);
        let statement = builder.build_query_as::<(i64,)>().inner;
        assert_eq!(statement.origin.file, file!());
        assert_eq!(statement.origin.line, line!() - 2);
        assert_eq!(statement.origin.result, Some("(i64,)"));
    }

    #[test]
    fn the_server_s_own_statement_has_to_render() {
        let unknown = "SELECT nothing_known(1)";
        let error = refused("crates/a/src/b.rs", unknown).expect("refused");
        assert_eq!(error.cause, "the function nothing_known");
        assert_eq!(refused("crates/a/src/b.rs", "SELECT 1"), None);
        assert!(is_the_servers("crates/a/src/b.rs"));
        for file in [
            "crates/a/tests/b.rs",
            "crates/a/src/b/tests.rs",
            "crates/a/src/b/tests/c.rs",
            "crates/ferrofin-db/src/test_support/postgres.rs",
            "crates/ferrofin-core/src/adoption_repairs.rs",
        ] {
            assert!(!is_the_servers(file), "{file}");
        }
    }

    #[test]
    fn a_line_of_a_test_is_told_from_the_server_s() {
        let here = super::source(file!()).expect("this file");
        assert!(is_in_tests(&here, line!()));
        let source = r#"#[cfg(test)]
use a::b;
fn first() {
    run();
}
#[cfg(test)]
#[allow(clippy::all)]
mod tests {
    const TEXT: &str = "{
}";
    fn second() {}
}
fn third() {
}
/// Counts.
#[cfg(test)]
// Of the tests.
thread_local! {
    static A: B = c();
}

pub(crate) fn fourth() {
}
"#;
        let in_tests: Vec<u32> = (1..=23).filter(|line| is_in_tests(source, *line)).collect();
        assert_eq!(in_tests, [2, 8, 9, 10, 11, 12, 18, 19, 20, 21]);
    }

    /// The whole way: a statement that runs on SQLite comes to [`check`].
    #[tokio::test]
    #[should_panic(
        expected = "none/src/none.rs:1: no PostgreSQL text for the function lower_or_so"
    )]
    async fn a_statement_that_does_not_render_stops_the_test_that_runs_it() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await;
        let pool = sql::Pool::Sqlite(pool.expect("a database"));
        let mut builder = sql::QueryBuilder::new("SELECT lower_or_so(");
        builder.push_bind("A").push(")");
        let mut statement = builder.build();
        statement.origin.file = "none/src/none.rs";
        statement.origin.line = 1;
        let _ = statement.execute(&pool).await;
    }
}
