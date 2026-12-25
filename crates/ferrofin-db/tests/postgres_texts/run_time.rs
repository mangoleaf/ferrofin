//! Whether PostgreSQL takes the statements the suites ran on SQLite, those put
//! together at run time among them, with the types they bound and read.
//!
//! A debug build logs them where `FERROFIN_STATEMENT_LOG` says
//! (`src/sql/run_time.rs`). CI runs this test on the log of the whole workspace. A
//! log of one crate shows what that crate runs. Begin with an empty directory: a log
//! of earlier sources has other lines.
//!
//! ```bash
//! export FERROFIN_STATEMENT_LOG=$PWD/target/statements
//! cargo nextest run -p ferrofin-core
//! FERROFIN_TEST_DATABASE_URL=postgres://… \
//!   cargo nextest run -p ferrofin-db --test postgres_texts --run-ignored only
//! ```
//!
//! `data/postgres_pending_runs.txt` has a line for each function and reason that
//! does not pass yet, since one function can put many texts together. The line stands
//! for all of them, and hides a new one that fails there for the same reason. As the
//! lists of the literal texts, it only gets shorter: `FERROFIN_UPDATE_STATEMENTS=1`
//! before the last command takes off what is done.

use std::collections::{BTreeMap, BTreeSet};

use ferrofin_db::test_support::postgres::TestServer;
use proc_macro2::{Delimiter, TokenTree};
use serde_json::Value;

use super::prepare::{add_row_types, check};
use super::{
    Call, PENDING, REJECTED, Sources, data, group, is_ident, is_punct, one_line, read_list, report,
    updates, write,
};

/// The functions whose statements PostgreSQL cannot run yet.
const PENDING_RUNS: &str = "postgres_pending_runs.txt";

/// The function that line `line` of a file is in, empty where it is in none. `trees`
/// has no test code, so the answer for a line of it is `None`.
fn function(trees: &[TokenTree], line: usize) -> Option<String> {
    let mut name = String::new();
    let mut is_here = false;
    for (at, tree) in trees.iter().enumerate() {
        if is_ident(Some(tree), "fn") {
            name = trees.get(at + 1).map(ToString::to_string)?;
        }
        let span = tree.span();
        let has_line = (span.start().line..=span.end().line).contains(&line);
        if let Some(body) = group(Some(tree), Delimiter::Brace) {
            let inside: Vec<TokenTree> = body.stream().into_iter().collect();
            if has_line && let Some(inner) = function(&inside, line) {
                return Some(if inner.is_empty() { name } else { inner });
            }
            name.clear();
        } else {
            is_here |= has_line;
        }
        if is_punct(Some(tree), ';') {
            name.clear();
        }
    }
    is_here.then(String::new)
}

/// `(String,Option<i64>)` for what the compiler calls
/// `(alloc::string::String, core::option::Option<i64>)`.
fn without_paths(kind: &str) -> String {
    // A type of a function's own: `<A as B>::c::{{closure}}::Row`.
    let kind = kind.rsplit_once("}::").map_or(kind, |(_, name)| name);
    kind.split_inclusive(['<', '>', '(', ')', ',', ' '])
        .filter_map(|word| word.rsplit("::").next())
        .collect::<String>()
        .replace(' ', "")
}

/// A line of the log as the call it was.
fn logged(line: &str) -> Call {
    let line: Value = serde_json::from_str(line).expect("a line of the log");
    let text = |key: &str| line[key].as_str().map(str::to_owned);
    let binds = line["binds"].as_array().expect("the binds").iter();
    let binds = binds.map(|kind| match kind.as_str() {
        Some("Bool") => Some("boolean"),
        Some("I32") => Some("integer"),
        Some("I64") => Some("bigint"),
        Some("F64") => Some("double precision"),
        Some("Text") => Some("text"),
        Some("Bytes") => Some("bytea"),
        kind => panic!("a value of an unknown kind: {kind:?}"),
    });
    Call {
        file: text("file").expect("a file"),
        line: line["line"]
            .as_u64()
            .and_then(|line| line.try_into().ok())
            .expect("a line"),
        text: text("sql"),
        by_hand: text("on_postgres"),
        is_built: true,
        result: text("result").map_or_else(String::new, |kind| without_paths(&kind)),
        binds: binds.collect(),
    }
}

/// The statements of the server's own code in the log, with the function of each.
fn ran(sources: &Sources) -> Vec<(Call, String)> {
    let dir = std::env::var_os("FERROFIN_STATEMENT_LOG")
        .expect("FERROFIN_STATEMENT_LOG has to name the log of a run of the suites");
    let mut found = Vec::new();
    for file in std::fs::read_dir(dir).expect("the log") {
        let path = file.expect("a file of the log").path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let call = logged(&std::fs::read_to_string(path).expect("a line of the log"));
        // Where a unit test of the log says its statement is from.
        if call.file.starts_with("none/") {
            continue;
        }
        let trees = sources.files.get(&call.file).unwrap_or_else(|| {
            panic!(
                "{} ran a statement and is not a source of the server's. End the name of a \
                 file of tests in `tests.rs`, and begin with an empty log.",
                call.file
            )
        });
        if let Some(function) = function(trees, call.line) {
            found.push((call, function));
        }
    }
    found.sort_by(|(a, _), (b, _)| (&a.file, a.line, &a.text).cmp(&(&b.file, b.line, &b.text)));
    found
}

/// Needs the log and the server that `FERROFIN_TEST_DATABASE_URL` names.
#[tokio::test]
#[ignore = "needs a run of the suites with FERROFIN_STATEMENT_LOG"]
async fn every_statement_that_ran_prepares_and_reads_as_its_type() {
    let server = TestServer::from_env().expect("FERROFIN_TEST_DATABASE_URL has to name a server");
    let database = server.migrated().await;
    let pools = database.connect().await;
    let mut connection = pools.read.acquire().await.expect("a connection");
    let sources = Sources::read();
    let mut row_types = Vec::new();
    for (file, trees) in &sources.files {
        add_row_types(file, trees, &mut row_types);
    }

    let ran = ran(&sources);
    assert!(!ran.is_empty(), "the log has no statement of the server's");
    let literal = read_list(PENDING);
    let mut files = BTreeSet::new();
    let mut failing = BTreeMap::new();
    for (call, function) in &ran {
        let (file, line) = (&call.file, call.line);
        files.insert(file.as_str());
        let text = call.text.as_deref().expect("a text");
        let cause = match call.on_postgres(text) {
            Err(error) => error.cause,
            Ok(postgres) => match check(&mut connection, &row_types, call, &postgres).await {
                Err(error) => format!("{REJECTED}{error}"),
                Ok(Some(misread)) => misread,
                Ok(None) => continue,
            },
        };
        let text = one_line(text);
        if literal.get(&(file.clone(), text.clone())) == Some(&cause) {
            continue;
        }
        let problem = format!(
            "{file}:{line} {function}: {cause}\n    {text}\n    binds {:?}",
            call.binds
        );
        failing
            .entry(format!("{file} {function}: {cause}"))
            .or_insert(problem);
    }

    let mut listed = std::fs::read_to_string(data(PENDING_RUNS)).expect("the list");
    // A log of one crate says nothing about the files of another.
    let is_done = |line: &str| {
        let file = line.split(' ').next().unwrap_or_default();
        !failing.contains_key(line) && (files.contains(file) || !sources.files.contains_key(file))
    };
    if updates() {
        let left = listed.lines().filter(|line| !is_done(line));
        let left: Vec<String> = left.map(str::to_owned).collect();
        write(PENDING_RUNS, &left);
        listed = left.join("\n");
    }
    let mut problems: Vec<String> = failing
        .iter()
        .filter(|(line, _)| !listed.lines().any(|listed| listed == *line))
        .map(|(_, problem)| problem.clone())
        .collect();
    let done = listed.lines().filter(|line| is_done(line));
    problems.extend(done.map(|line| {
        format!("passes, or no test runs it. Take it off data/{PENDING_RUNS}:\n    {line}")
    }));
    report(
        &problems,
        "A test ran the statements with a line on SQLite, and PostgreSQL cannot run them, or \
         answers with another type than the source reads: correct them.",
    );
}

#[test]
fn a_line_belongs_to_its_function_and_not_to_a_test() {
    let source = r"
        fn first() {
            run();
        }
        static A: B = B::new(|| run());
        impl A {
            const B: i64 = 1;
            #[cfg(test)]
            fn for_a_test() {
                run();
            }
            async fn second(&self) -> Vec<u8> {
                if true { run(); }
            }
        }
        #[cfg(test)]
        mod tests {
            fn third() { run(); }
        }
    ";
    let trees = super::without_tests(source.parse().expect("Rust"), &mut Vec::new());
    let functions: Vec<Option<String>> = source
        .lines()
        .enumerate()
        .filter(|(_, text)| text.contains("run()"))
        .map(|(line, _)| function(&trees, line + 1))
        .collect();
    let named = |name: &str| Some(name.to_owned());
    assert_eq!(
        functions,
        [named("first"), named(""), None, named("second"), None]
    );
}

#[test]
fn the_compiler_s_name_of_a_type_loses_its_paths() {
    for (name, kind) in [
        ("(alloc::string::String,)", "(String,)"),
        (
            "(core::option::Option<alloc::vec::Vec<u8>>, i64)",
            "(Option<Vec<u8>>,i64)",
        ),
        ("<a::B as c::D>::e::{{closure}}::Row", "Row"),
    ] {
        assert_eq!(without_paths(name), kind);
    }
}

/// A statement PostgreSQL cannot prepare, one that binds another type than the
/// column's and one that reads another each fail.
#[tokio::test]
async fn a_statement_that_ran_with_a_wrong_type_fails() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let pools = database.connect().await;
    let mut connection = pools.read.acquire().await.expect("a connection");
    let id = r#"SELECT "InternalId" FROM "Users" WHERE "Id" IN (?, ?)"#;
    let number = r#"SELECT "InternalId" FROM "Users" WHERE "InternalId" = ?"#;
    let mut answers = Vec::new();
    for (sql, binds, result) in [
        (id, vec!["Text", "Text"], "(i64,)"),
        (number, vec!["I64"], "(core::option::Option<i64>,)"),
        (r#"SELECT "Nothing" FROM "Users""#, vec![], "(i64,)"),
        (number, vec!["Text"], "(i64,)"),
        (id, vec!["Text", "Text"], "(alloc::string::String,)"),
        (id, vec!["Text", "Text"], "a::Unheard"),
    ] {
        let line = serde_json::json!({
            "file": "a.rs", "line": 1, "sql": sql, "binds": binds, "result": result,
        });
        let call = logged(&line.to_string());
        let postgres = call.on_postgres(sql).expect("rendered");
        let answer = check(&mut connection, &[], &call, &postgres).await;
        answers.push(answer.map_or_else(|error| error, Option::unwrap_or_default));
    }
    assert_eq!(
        answers,
        [
            "",
            "",
            r#"column "Nothing" does not exist"#,
            "operator does not exist: bigint = text",
            "column 1 is INT8, read as String",
            "this test does not know the row type Unheard",
        ]
    );
}
