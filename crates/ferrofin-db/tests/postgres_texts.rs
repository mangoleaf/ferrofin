//! Every statement of the sources, as PostgreSQL's text.
//!
//! The test reads the sources for the calls of the statement type
//! (`sql::query…`, [`ferrofin_db::sql`]) and takes the text of each that passes
//! a literal, a `const` or a `concat!`. It renders each for PostgreSQL and
//! compares the texts with `data/postgres_statements.txt`, so that a change of a
//! rule shows every statement it touches, and a statement no test runs is
//! rendered too. That needs no database.
//!
//! With `FERROFIN_TEST_DATABASE_URL` set ([`ferrofin_db::test_support`]) a second
//! test (`prepare`) has PostgreSQL prepare every rendered text with the types its
//! call binds, and compares the columns it answers with to the types the call
//! reads: sqlx decodes an `i64` from a BIGINT only. Both fail with the file and the
//! line of the call.
//!
//! `data/postgres_pending.txt` lists the statements PostgreSQL cannot run yet,
//! with the reason: the renderer's, or the server's (`PostgreSQL: …`) when it
//! prepares the rendered text. `data/postgres_undecoded.txt` lists those it runs and
//! whose columns have another type than the source reads. The lists only get
//! shorter. A statement that does not pass and is on neither fails the test, and so
//! does one that is on a list and is gone from the sources, or passes now.
//!
//! Text put together at run time (`format!`, a `QueryBuilder`) is in no source: a
//! third test (`run_time`) checks what the suites ran. A whole statement behind an
//! `AssertSqlSafe` is here, once [`NO_CALL_FOUND`] lists it.
//!
//! After a change of a statement or a rule, write the snapshot again and read what
//! changed in it. That also takes what is done off the lists, those of the second
//! test only with the server. One test at a time, because they write the same file:
//!
//! ```bash
//! FERROFIN_UPDATE_STATEMENTS=1 cargo nextest run -j1 -p ferrofin-db --test postgres_texts
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use ferrofin_db::sql::{RenderError, render};
use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};

#[path = "postgres_texts/prepare.rs"]
mod prepare;
#[path = "postgres_texts/run_time.rs"]
mod run_time;

/// The files whose statements only SQLite ever runs. Beside them, the calls made
/// with sqlx itself (`sqlx::query…`) belong to the one backend whose types they
/// name, and only `ferrofin-db` makes them.
///
/// One part of `adoption_repairs.rs` runs on PostgreSQL too, the rewrite of paths
/// after a moved data directory. Its tests (`program_data_tests`,
/// `program_data_move.rs`) run those statements there instead.
const SQLITE_ONLY: &[&str] = &["crates/ferrofin-core/src/adoption_repairs.rs"];

/// PostgreSQL's text of every statement, by file.
const SNAPSHOT: &str = "postgres_statements.txt";

/// The statements PostgreSQL cannot run yet.
const PENDING: &str = "postgres_pending.txt";

/// What a reason on that list starts with when it is the server's.
const REJECTED: &str = "PostgreSQL: ";

/// How many calls of a file run a text that only the running program has, though
/// they do not say so with `AssertSqlSafe`. A test has to run each.
const CHOSEN_AT_RUN_TIME: &[(&str, usize)] = &[
    // The scan's two upserts, made from `UPSERT_SQL`.
    ("crates/ferrofin-core/src/item_persistence_service.rs", 2),
];

/// The words a statement starts with.
const STARTS: [&str; 11] = [
    "SELECT",
    "WITH",
    "INSERT",
    "UPDATE",
    "DELETE",
    "SAVEPOINT",
    "RELEASE",
    "ROLLBACK",
    "PRAGMA",
    "REPLACE",
    "VACUUM",
];

/// The statements that say PostgreSQL's text themselves (`on_postgres`) because no
/// rule can make it, by file and SQLite text, each with the reason. A `…` stands
/// for the rest of a long one.
const BY_HAND: &[(&str, &str, &str)] = &[
    (
        "crates/ferrofin-core/src/item_persistence_service.rs",
        r#"SELECT "seq" FROM "sqlite_sequence" …"#,
        "the number a purge does not turn back is in no table of both: PostgreSQL has a function \
         for the column's sequence",
    ),
    (
        "crates/ferrofin-core/src/item_persistence_service.rs",
        r#"SELECT m."name", p."from", upper(p."on_delete") = 'CASCADE' …"#,
        "each has its foreign keys in a catalog of its own, and only this statement reads them",
    ),
];

/// Texts that start like a statement and that the reader finds no call for, by
/// file, each with the reason. A `…` stands for the rest of a long one.
const NO_CALL_FOUND: &[(&str, &str, &str)] = &[
    (
        "crates/ferrofin-core/src/intro_skipper_repository.rs",
        r#"UPDATE "FerrofinIntroSkipperAnalyzedItems" SET "ConfigHash" = ?4 …"#,
        WHOLE,
    ),
    (
        "crates/ferrofin-core/src/item_persistence_service.rs",
        r#"DELETE FROM "UserData" AS l WHERE l."ItemId" = ?1 AND l."CustomDataKey" = ?2 …"#,
        WHOLE,
    ),
    (
        "crates/ferrofin-core/src/media_segment_manager.rs",
        r#"SELECT * FROM "MediaSegments" WHERE "SegmentProviderId" = ?1 ORDER BY "StartTicks""#,
        WHOLE,
    ),
    (
        "crates/ferrofin-core/src/media_segment_repository.rs",
        r#"SELECT * FROM "MediaSegments" WHERE "ItemId" = ?1 ORDER BY "StartTicks""#,
        WHOLE,
    ),
    (ITEM_QUERY, "SELECT bi.*", PIECE),
    (
        ITEM_QUERY,
        r#"SELECT bi.* FROM (SELECT bi.rowid AS "RowId""#,
        PIECE,
    ),
    (ITEM_QUERY, r#"SELECT bi."Id""#, PIECE),
    (ITEM_QUERY, r#"SELECT bi."Id", bi."CleanName""#, PIECE),
    (
        ITEM_QUERY,
        r#"SELECT bi."Id", bi."Type", bi."ParentId", bi."SeasonId", …"#,
        PIECE,
    ),
    (
        ITEM_QUERY,
        r#"SELECT bi."Id" AS "Id", bi."PresentationUniqueKey" …"#,
        PIECE,
    ),
    (
        ITEM_QUERY,
        r#"SELECT bi."SeriesName" AS "SeriesName", …"#,
        PIECE,
    ),
    (ITEM_QUERY, r#"SELECT bi."Type", COUNT(*)"#, PIECE),
    (ITEM_QUERY, "SELECT COUNT(*)", PIECE),
    (
        ITEM_QUERY,
        r#"SELECT COALESCE(MIN(CASE WHEN bi."PrimaryVersionId" …"#,
        PIECE,
    ),
    (
        ITEM_QUERY,
        r#"WITH closure_roots("Id") AS (SELECT value …"#,
        PIECE,
    ),
    (ITEM_QUERY, "WITH movie_reps AS MATERIALIZED …", PIECE),
    (ITEM_QUERY, "WITH page_reps AS MATERIALIZED (", PIECE),
    (
        "crates/ferrofin-livetv/src/dvr_repository.rs",
        r#"SELECT r."Id",r."ChannelId",r."TimerId",r."SeriesTimerId", …"#,
        PIECE,
    ),
    (
        "crates/ferrofin-livetv/src/guide_repository.rs",
        r#"SELECT p."Id",p."ChannelId",p."StartDate",p."EndDate",p."Title", …"#,
        PIECE,
    ),
    (
        "crates/ferrofin-livetv/src/manager.rs",
        r#"SELECT COUNT(*) FROM "FerrofinLiveTvPrograms" p JOIN "FerrofinLiveTvChannels" c ON c."Id" = p."ChannelId""#,
        PIECE,
    ),
    (
        "crates/ferrofin-db/src/copy/check.rs",
        "SELECT pg_database_size(current_database())",
        SQLX,
    ),
    (
        "crates/ferrofin-db/src/copy/check.rs",
        "SELECT pg_advisory_unlock_all()",
        SQLX,
    ),
    (
        "crates/ferrofin-db/src/copy/side.rs",
        "SELECT t.name, c.name FROM sqlite_master AS t …",
        SQLX,
    ),
    (
        "crates/ferrofin-db/src/copy/side.rs",
        "SELECT t.relname::text, a.attname::text FROM pg_class AS t …",
        SQLX,
    ),
    (
        "crates/ferrofin-db/src/database.rs",
        r#"SELECT COUNT(*) FROM "_sqlx_migrations""#,
        SQLX,
    ),
    (
        "crates/ferrofin-db/src/database.rs",
        r#"SELECT COUNT(*) FROM "__EFMigrationsHistory""#,
        SQLX,
    ),
    (
        "crates/ferrofin-db/src/export/counts.rs",
        r#"SELECT COALESCE(SUM("n" - 1), 0) FROM (SELECT COUNT(*) AS "n" FROM "BaseItems" …"#,
        SQLX,
    ),
    (
        "crates/ferrofin-db/src/export/refusal.rs",
        "SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations",
        BOTH,
    ),
    (
        "crates/ferrofin-db/src/export/refusal.rs",
        r#"SELECT "Key", "Value" FROM "FerrofinMeta""#,
        BOTH,
    ),
    (
        "crates/ferrofin-db/src/export/refusal.rs",
        r#"SELECT "Generation", CAST("MembershipImportDone" AS TEXT) …"#,
        BOTH,
    ),
    (
        "crates/ferrofin-db/src/export/refusal.rs",
        r#"SELECT "MigrationId", "ProductVersion" FROM "__EFMigrationsHistory" …"#,
        BOTH,
    ),
    (
        "crates/ferrofin-db/src/postgres/schema.rs",
        "SELECT pid, application_name, client_addr, state, …",
        SQLX,
    ),
    (
        "crates/ferrofin-db/src/sql/render/rules.rs",
        "INSERT OR IGNORE with an ON CONFLICT",
        "an error message",
    ),
];

/// The file that puts the item queries together. It runs none itself.
const ITEM_QUERY: &str = "crates/ferrofin-core/src/translate_query.rs";

/// A whole statement behind an `AssertSqlSafe`. It is rendered like the others,
/// but the reader does not know what its call binds and reads.
const WHOLE: &str = "a whole statement its call takes by AssertSqlSafe";

/// A statement made with sqlx itself, for the one backend whose types it names.
const SQLX: &str = "sqlx itself runs it";

/// A statement made with sqlx itself that both databases take as it is. The tests
/// of the copy (`src/copy/tests/postgres.rs`) run it on each.
const BOTH: &str = "sqlx itself runs it, on both databases";

/// The start of a text that a builder puts together.
const PIECE: &str = "the start of a text a QueryBuilder puts together";

/// A call that makes a statement.
struct Call {
    file: String,
    line: usize,
    /// SQLite's text, `None` when only the running program has it.
    text: Option<String>,
    /// PostgreSQL's text, where the call says it (`on_postgres`).
    by_hand: Option<String>,
    /// Whether the call says that its text is put together at run time
    /// (`AssertSqlSafe`).
    is_built: bool,
    /// The type a row is read as, empty where neither the call nor its `let`
    /// names it.
    result: String,
    /// The PostgreSQL type of each value the call binds where it is made, `None`
    /// where the source does not say.
    binds: Vec<Option<&'static str>>,
}

impl Call {
    /// The text PostgreSQL runs for `text`, SQLite's.
    fn on_postgres(&self, text: &str) -> Result<String, RenderError> {
        match &self.by_hand {
            Some(by_hand) => Ok(by_hand.clone()),
            None => render(text),
        }
    }
}

/// A function that makes a statement of a text it is given: its calls say what
/// runs.
struct Helper {
    file: String,
    name: String,
    /// Which argument is the text, not counting `self`.
    argument: usize,
    result: String,
    binds: Vec<Option<&'static str>>,
}

/// The sources, as tokens without the test code.
struct Sources {
    files: BTreeMap<String, Vec<TokenTree>>,
    /// The names each file defines outside any block, for the other files.
    names: Vec<Names>,
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

fn is_punct(tree: Option<&TokenTree>, punct: char) -> bool {
    matches!(tree, Some(TokenTree::Punct(found)) if found.as_char() == punct)
}

fn is_ident(tree: Option<&TokenTree>, name: &str) -> bool {
    matches!(tree, Some(TokenTree::Ident(found)) if found == name)
}

fn group(tree: Option<&TokenTree>, delimiter: Delimiter) -> Option<&Group> {
    match tree {
        Some(TokenTree::Group(group)) if group.delimiter() == delimiter => Some(group),
        _ => None,
    }
}

/// `stream` without the items under `#[cfg(test)]`. Those that are a module in a
/// file of its own are added to `test_modules`, by name.
fn without_tests(stream: TokenStream, test_modules: &mut Vec<String>) -> Vec<TokenTree> {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut kept = Vec::new();
    let mut at = 0;
    while at < trees.len() {
        let attribute = is_punct(trees.get(at), '#')
            .then(|| group(trees.get(at + 1), Delimiter::Bracket))
            .flatten()
            .map(|attribute| attribute.stream().to_string().replace(' ', ""));
        let for_tests = attribute.is_some_and(|text| {
            ["cfg(test", "cfg(all(test", "cfg(any(test"]
                .iter()
                .any(|start| text.starts_with(start))
        });
        if !for_tests {
            kept.push(match &trees[at] {
                TokenTree::Group(group) => {
                    let inside = without_tests(group.stream(), test_modules);
                    let mut inner = Group::new(group.delimiter(), inside.into_iter().collect());
                    inner.set_span(group.span());
                    TokenTree::Group(inner)
                }
                other => other.clone(),
            });
            at += 1;
            continue;
        }
        // To the end of the item: its body, or the `;` of one that has none.
        let end = (at..trees.len())
            .find(|&end| {
                is_punct(trees.get(end), ';') || group(trees.get(end), Delimiter::Brace).is_some()
            })
            .unwrap_or(trees.len());
        if is_punct(trees.get(end), ';') && is_ident(trees.get(end - 2), "mod") {
            test_modules.push(trees[end - 1].to_string());
        }
        at = end + 1;
    }
    kept
}

/// What names stand for: the tokens of `const NAME: &str = …;`, of
/// `macro_rules! name { () => { … } }` under `name!`, and of
/// `fn name(…) -> &'static str { … }` under `name()`.
type Names = HashMap<String, Vec<TokenTree>>;

/// A block, up to the token a call is in.
#[derive(Clone, Copy)]
struct Scope<'a> {
    before: &'a [TokenTree],
    names: &'a Names,
    /// The block around this one.
    outer: Option<&'a Scope<'a>>,
}

impl<'a> Scope<'a> {
    /// This block and those around it.
    fn outwards(&'a self) -> impl Iterator<Item = &'a Scope<'a>> {
        std::iter::successors(Some(self), |scope| scope.outer)
    }
}

/// The names `trees` defines, not those of the blocks in it.
fn names(trees: &[TokenTree]) -> Names {
    let mut names = Names::new();
    for at in 0..trees.len() {
        if is_ident(trees.get(at), "const") && is_punct(trees.get(at + 2), ':') {
            let find = |punct| (at..trees.len()).find(|&at| is_punct(trees.get(at), punct));
            if let (Some(equals), Some(end)) = (find('='), find(';'))
                && equals < end
            {
                names.insert(trees[at + 1].to_string(), trees[equals + 1..end].to_vec());
            }
        } else if is_ident(trees.get(at), "macro_rules")
            && let Some(TokenTree::Group(rules)) = trees.get(at + 3)
            && let Some(TokenTree::Group(body)) = rules.stream().into_iter().nth(3)
        {
            let name = format!("{}!", trees[at + 2]);
            names.insert(name, body.stream().into_iter().collect());
        } else if is_ident(trees.get(at), "fn")
            && is_ident(trees.get(at + 8), "str")
            && let Some(TokenTree::Group(body)) = trees.get(at + 9)
        {
            // `fn name ( … ) - > & ' static str { … }`
            let name = format!("{}()", trees[at + 1]);
            names.insert(name, body.stream().into_iter().collect());
        }
    }
    names
}

impl Sources {
    fn read() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut paths = Vec::new();
        for group in ["crates", "apps"] {
            for entry in std::fs::read_dir(root.join(group)).into_iter().flatten() {
                rust_files(&entry.expect("a crate").path().join("src"), &mut paths);
            }
        }
        let mut files = BTreeMap::new();
        let mut of_tests = Vec::new();
        for path in paths {
            let text = std::fs::read_to_string(&path).expect("source file");
            // The rest cannot hold a statement or a name of one.
            if !["sql", "const ", "cfg(test"]
                .iter()
                .any(|word| text.contains(word))
            {
                continue;
            }
            let stream = text.parse().expect("Rust source");
            let mut test_modules = Vec::new();
            let trees = without_tests(stream, &mut test_modules);
            let stem = path.file_stem().unwrap_or_default();
            let inside = if stem == "lib" || stem == "main" {
                path.with_file_name("")
            } else {
                path.with_extension("")
            };
            of_tests.extend(test_modules.iter().map(|module| inside.join(module)));
            files.insert(path, trees);
        }
        files.retain(|path, _| {
            !of_tests
                .iter()
                .any(|module| path.with_extension("").starts_with(module))
        });
        let names = files.values().map(|trees| names(trees)).collect();
        let relative = |path: &Path| {
            let path = path.strip_prefix(&root).expect("inside the workspace");
            path.to_string_lossy().replace('\\', "/")
        };
        let files = files
            .into_iter()
            .map(|(path, trees)| (relative(&path), trees))
            .collect();
        Self { files, names }
    }

    /// What `name` stands for inside `scope`, or in the one file that has it.
    fn named<'a>(&'a self, name: &str, scope: &'a Scope<'a>) -> Option<&'a [TokenTree]> {
        let near = scope.outwards().find_map(|scope| scope.names.get(name));
        let mut far = self.names.iter().filter_map(|names| names.get(name));
        let found = near.or_else(|| far.next().filter(|_| far.next().is_none()));
        found.map(Vec::as_slice)
    }

    /// The text an argument stands for, if the source has it.
    fn text(&self, argument: &[TokenTree], scope: &Scope<'_>) -> Option<String> {
        let argument = match argument {
            [rest @ .., last] if is_punct(Some(last), ',') => rest,
            all => all,
        };
        match argument {
            [TokenTree::Literal(literal)] => match syn::Lit::new(literal.clone()) {
                syn::Lit::Str(text) => Some(text.value()),
                _ => None,
            },
            [TokenTree::Group(group)] => {
                self.text(&group.stream().into_iter().collect::<Vec<_>>(), scope)
            }
            [
                path @ ..,
                TokenTree::Ident(name),
                bang,
                TokenTree::Group(pieces),
            ] if is_punct(Some(bang), '!') && is_path(path) => {
                if name != "concat" {
                    return self.text(self.named(&format!("{name}!"), scope)?, scope);
                }
                let pieces: Vec<TokenTree> = pieces.stream().into_iter().collect();
                pieces
                    .split(|tree| is_punct(Some(tree), ','))
                    .filter(|piece| !piece.is_empty())
                    .map(|piece| self.text(piece, scope))
                    .collect()
            }
            [path @ .., TokenTree::Ident(name)] if is_path(path) => {
                let name = name.to_string();
                let is_const = !name.contains(|letter: char| letter.is_ascii_lowercase());
                self.text(self.named(&name, scope).filter(|_| is_const)?, scope)
            }
            _ => None,
        }
    }

    /// The texts an argument is one of: those in the `let` or `for` that binds
    /// the variable, or in the body of the function that returns it. One `None`
    /// when there are none.
    fn choices(&self, argument: &[TokenTree], scope: &Scope<'_>) -> Vec<Option<String>> {
        let mut texts = Vec::new();
        match argument {
            [TokenTree::Ident(variable)] => {
                let variable = variable.to_string();
                let binding = scope.outwards().find_map(|scope| {
                    let trees = scope.before;
                    let at = (1..trees.len()).rfind(|&at| {
                        is_ident(trees.get(at), &variable)
                            && ["let", "for"]
                                .iter()
                                .any(|word| is_ident(trees.get(at - 1), word))
                    })?;
                    let end = (at..trees.len()).find(|&end| is_punct(trees.get(end), ';'));
                    Some(&trees[at + 1..end.unwrap_or(trees.len())])
                });
                self.add_texts(binding.unwrap_or_default(), scope, &mut texts);
            }
            [.., TokenTree::Ident(function), TokenTree::Group(_)] => {
                let body = self.named(&format!("{function}()"), scope);
                self.add_texts(body.unwrap_or_default(), scope, &mut texts);
            }
            _ => {}
        }
        if texts.is_empty() {
            texts.push(None);
        }
        texts
    }

    /// Adds every statement among `trees`. What sets one apart from another text is
    /// the word it starts with.
    fn add_texts(&self, trees: &[TokenTree], scope: &Scope<'_>, texts: &mut Vec<Option<String>>) {
        for at in 0..trees.len() {
            let is_macro = is_punct(trees.get(at + 1), '!');
            let end = if is_macro { at + 3 } else { at + 1 };
            let text = trees.get(at..end).and_then(|trees| self.text(trees, scope));
            let text = text.filter(|text| {
                let first = text.split_whitespace().next().unwrap_or_default();
                STARTS.contains(&first.to_uppercase().as_str())
            });
            if text.is_some() {
                texts.push(text);
            } else if let Some(TokenTree::Group(group)) = trees.get(at) {
                let inside: Vec<TokenTree> = group.stream().into_iter().collect();
                self.add_texts(&inside, scope, texts);
            }
        }
    }

    /// Every statement call, in the order of the sources: the calls of a
    /// [`Helper`] instead of its own, and the texts that are [`WHOLE`].
    fn calls(&self) -> Vec<Call> {
        let mut calls = self.found_calls();
        for (file, trees) in &self.files {
            for Text { line, sql, .. } in statement_texts(trees) {
                if entry(NO_CALL_FOUND, file, &sql).is_some_and(|(.., reason)| *reason == WHOLE) {
                    calls.push(Call {
                        file: file.clone(),
                        line,
                        text: Some(sql),
                        by_hand: None,
                        is_built: false,
                        result: String::new(),
                        binds: Vec::new(),
                    });
                }
            }
        }
        calls.sort_by(|a, b| a.file.cmp(&b.file));
        calls
    }

    /// The calls whose text the reader can follow.
    fn found_calls(&self) -> Vec<Call> {
        let mut helpers = Vec::new();
        loop {
            let known = helpers.len();
            let mut calls = Vec::new();
            for (file, trees) in &self.files {
                if !SQLITE_ONLY.contains(&file.as_str()) {
                    self.add_calls(file, trees, None, &mut helpers, &mut calls);
                }
            }
            // A helper found last may be called by one read before it.
            if helpers.len() == known {
                return calls;
            }
        }
    }

    fn add_calls(
        &self,
        file: &str,
        trees: &[TokenTree],
        outer: Option<&Scope<'_>>,
        helpers: &mut Vec<Helper>,
        calls: &mut Vec<Call>,
    ) {
        let names = names(trees);
        let mut by_hand_at = None;
        for at in 0..trees.len() {
            let scope = Scope {
                before: &trees[..at],
                names: &names,
                outer,
            };
            if let Some(TokenTree::Group(group)) = trees.get(at) {
                let inside: Vec<TokenTree> = group.stream().into_iter().collect();
                self.add_calls(file, &inside, Some(&scope), helpers, calls);
            }
            if let Some(helper) = helpers
                .iter()
                .find(|helper| helper.file == file && is_ident(trees.get(at), &helper.name))
                && !is_ident(trees.get(at.wrapping_sub(1)), "fn")
                && let Some(arguments) = group(trees.get(at + 1), Delimiter::Parenthesis)
            {
                let arguments: Vec<TokenTree> = arguments.stream().into_iter().collect();
                let argument = arguments
                    .split(|tree| is_punct(Some(tree), ','))
                    .nth(helper.argument)
                    .unwrap_or_default();
                let (result, binds) = (helper.result.clone(), helper.binds.clone());
                self.add_call(
                    (file, &trees[at]),
                    argument,
                    (result, binds),
                    &scope,
                    helpers,
                    calls,
                );
            }
            let line = || trees[at].span().start().line;
            assert!(
                by_hand_at == Some(at)
                    || !is_ident(trees.get(at), "on_postgres")
                    || !is_punct(trees.get(at.wrapping_sub(1)), '.')
                    || group(trees.get(at + 1), Delimiter::Parenthesis).is_none(),
                "{file}:{}: call `on_postgres` on `sql::query…(…)` itself, before the binds, so \
                 that this test finds it",
                line()
            );
            let Some((constructor, open)) = statement_call(trees, at) else {
                continue;
            };
            assert!(
                !is_ident(trees.get(at), "sqlx") || file.starts_with("crates/ferrofin-db/"),
                "{file}:{}: make the statement with `sql::{constructor}`, which runs on either \
                 backend",
                line()
            );
            let Some(arguments) = group(trees.get(open), Delimiter::Parenthesis)
                .filter(|_| is_ident(trees.get(at), "sql"))
            else {
                continue;
            };
            let arguments: Vec<TokenTree> = arguments.stream().into_iter().collect();
            let mut binds_at = open + 1;
            let mut by_hand = None;
            if is_ident(trees.get(open + 2), "on_postgres")
                && let Some(text) = group(trees.get(open + 3), Delimiter::Parenthesis)
            {
                let text: Vec<TokenTree> = text.stream().into_iter().collect();
                by_hand = self.text(&text, &scope);
                assert!(
                    by_hand.is_some(),
                    "{file}:{}: `on_postgres` takes a literal, a `const` or a `concat!`",
                    line()
                );
                by_hand_at = Some(open + 2);
                binds_at = open + 4;
            }
            let first = calls.len();
            let reads = (result(trees, at, open), binds(&trees[binds_at..]));
            self.add_call(
                (file, &trees[at]),
                &arguments,
                reads,
                &scope,
                helpers,
                calls,
            );
            if by_hand.is_some() {
                assert!(
                    matches!(&calls[first..], [Call { text: Some(_), .. }]),
                    "{file}:{}: a statement with `on_postgres` has one text, SQLite's, that this \
                     test can read",
                    line()
                );
                calls[first].by_hand = by_hand;
            }
        }
    }

    /// Adds the call at `place` for each text `argument` stands for, or the
    /// function around it to `helpers`.
    fn add_call(
        &self,
        place: (&str, &TokenTree),
        argument: &[TokenTree],
        (result, binds): (String, Vec<Option<&'static str>>),
        scope: &Scope<'_>,
        helpers: &mut Vec<Helper>,
        calls: &mut Vec<Call>,
    ) {
        let file = place.0.to_owned();
        let texts = match self.text(argument, scope) {
            Some(text) => vec![Some(text)],
            None => self.choices(argument, scope),
        };
        if let ([None], [TokenTree::Ident(variable)]) = (texts.as_slice(), argument)
            && let Some((name, argument)) = parameter(scope, &variable.to_string())
        {
            let known = |helper: &Helper| helper.file == file && helper.name == name;
            if !helpers.iter().any(known) {
                helpers.push(Helper {
                    file,
                    name,
                    argument,
                    result,
                    binds,
                });
            }
            return;
        }
        for text in texts {
            calls.push(Call {
                file: file.clone(),
                line: place.1.span().start().line,
                text,
                by_hand: None,
                is_built: argument
                    .iter()
                    .any(|tree| is_ident(Some(tree), "AssertSqlSafe")),
                result: result.clone(),
                binds: binds.clone(),
            });
        }
    }
}

/// Whether the tokens before a name only say where it is (`super::`, `&`). A list
/// of names is no path to the last of them.
fn is_path(before: &[TokenTree]) -> bool {
    before.iter().all(|tree| {
        matches!(tree, TokenTree::Ident(_)) || [':', '&'].iter().any(|&c| is_punct(Some(tree), c))
    })
}

/// A text of the sources that starts like a statement.
struct Text {
    line: usize,
    sql: String,
    /// Whether it is one piece of a `concat!`, or stands in a macro for one.
    is_piece: bool,
}

/// The function that `at` starts the path of, when it makes a statement
/// (`sql::query…`), and where its arguments are.
fn statement_call(trees: &[TokenTree], at: usize) -> Option<(String, usize)> {
    let constructor = trees.get(at + 3)?.to_string();
    if !is_punct(trees.get(at + 1), ':')
        || !is_punct(trees.get(at + 2), ':')
        || !["query", "query_as", "query_scalar"].contains(&constructor.as_str())
    {
        return None;
    }
    let mut open = at + 4;
    if is_punct(trees.get(open), ':') {
        // `::<…>`
        let mut depth = 0;
        open = 1
            + (open + 2..trees.len()).find(|&at| {
                depth += i32::from(is_punct(trees.get(at), '<'));
                depth -= i32::from(is_punct(trees.get(at), '>'));
                depth == 0
            })?;
    }
    group(trees.get(open), Delimiter::Parenthesis).map(|_| (constructor, open))
}

/// Whether the group at `at` holds a piece of a text that only the running
/// program has: the statement type takes that by `AssertSqlSafe` or a builder.
fn is_put_together(trees: &[TokenTree], at: usize) -> bool {
    let before = |steps: usize| trees.get(at.wrapping_sub(steps));
    let is_one_of = |steps: usize, names: &[&str]| {
        let tree = before(steps);
        names.iter().any(|name| is_ident(tree, name))
    };
    (is_punct(before(1), '!') && is_one_of(2, &["format", "write", "writeln"]))
        || (is_punct(before(2), '.') && is_one_of(1, &["push", "push_str"]))
        || (is_one_of(1, &["new"]) && is_one_of(4, &["QueryBuilder"]))
        // `let mut text = String::from(…)`: more comes after it.
        || (is_one_of(1, &["from"]) && is_one_of(4, &["String"]) && is_one_of(7, &["mut"]))
}

/// Every text among `trees` that starts like a statement, but for the pieces
/// ([`is_put_together`]) and what sqlx itself runs.
fn statement_texts(trees: &[TokenTree]) -> Vec<Text> {
    let mut texts = Vec::new();
    add_statement_texts(trees, false, &mut texts);
    texts
}

fn add_statement_texts(trees: &[TokenTree], is_piece: bool, texts: &mut Vec<Text>) {
    let mut of_sqlx = None;
    for (at, tree) in trees.iter().enumerate() {
        if is_ident(Some(tree), "sqlx")
            && let Some((_, open)) = statement_call(trees, at)
        {
            of_sqlx = Some(open);
        }
        if let TokenTree::Group(group) = tree {
            if of_sqlx != Some(at) && !is_put_together(trees, at) {
                let is_macro =
                    |steps: usize, name| is_ident(trees.get(at.wrapping_sub(steps)), name);
                let is_piece = is_piece || is_macro(2, "concat") || is_macro(3, "macro_rules");
                let inside: Vec<TokenTree> = group.stream().into_iter().collect();
                add_statement_texts(&inside, is_piece, texts);
            }
        } else if let TokenTree::Literal(literal) = tree
            && let syn::Lit::Str(text) = syn::Lit::new(literal.clone())
            && let sql = text.value()
            && let Some((first, _)) = sql.trim_start().split_once(char::is_whitespace)
            && STARTS.contains(&first)
        {
            texts.push(Text {
                line: literal.span().start().line,
                sql,
                is_piece,
            });
        }
    }
}

/// The entry of `list` for the text.
fn entry<'a>(
    list: &'a [(&'a str, &'a str, &'a str)],
    file: &str,
    sql: &str,
) -> Option<&'a (&'a str, &'a str, &'a str)> {
    let sql = one_line(sql);
    list.iter().find(|(of, text, _)| {
        *of == file
            && match text.strip_suffix('…') {
                Some(start) => sql.starts_with(start.trim_end()),
                None => sql == *text,
            }
    })
}

/// The function around `scope` that has the parameter `variable`, and its place
/// there without `self`. `None` for one that other
/// files can call, because only its own is searched for calls.
fn parameter(scope: &Scope<'_>, variable: &str) -> Option<(String, usize)> {
    let (trees, at) = scope.outwards().find_map(|scope| {
        let trees = scope.before;
        let at = trees.iter().rposition(|tree| is_ident(Some(tree), "fn"))?;
        let ended = trees[at..]
            .iter()
            .any(|tree| is_punct(Some(tree), ';') || group(Some(tree), Delimiter::Brace).is_some());
        (!ended).then_some((trees, at))
    })?;
    let item = trees[..at].iter().rposition(|tree| {
        is_punct(Some(tree), ';') || group(Some(tree), Delimiter::Brace).is_some()
    });
    let is_public = trees[item.map_or(0, |item| item + 1)..at]
        .iter()
        .any(|tree| is_ident(Some(tree), "pub"));
    let parameters = trees[at..]
        .iter()
        .find_map(|tree| group(Some(tree), Delimiter::Parenthesis))?;
    let parameters: Vec<TokenTree> = parameters.stream().into_iter().collect();
    let position = parameters
        .split(|tree| is_punct(Some(tree), ','))
        .filter(|parameter| !parameter.iter().any(|tree| is_ident(Some(tree), "self")))
        .position(|parameter| {
            is_ident(parameter.first(), variable) && is_punct(parameter.get(1), ':')
        })?;
    (!is_public).then(|| (trees[at + 1].to_string(), position))
}

/// The type the call at `at`, with its arguments at `open`, reads a row as: that
/// of `query_as::<…>`, or of the `let` it ends.
fn result(trees: &[TokenTree], at: usize, open: usize) -> String {
    let text = |trees: &[TokenTree]| -> String {
        let text: String = trees.iter().map(ToString::to_string).collect();
        text.replace(' ', "")
    };
    if open > at + 4 {
        return text(&trees[at + 7..open - 1]);
    }
    // Over the path before `sql`.
    let mut equals = at;
    while equals >= 3 && is_punct(trees.get(equals - 1), ':') {
        equals -= 3;
    }
    let start = (0..equals)
        .rfind(|&at| is_ident(trees.get(at), "let") || is_punct(trees.get(at), ';'))
        .filter(|&at| is_ident(trees.get(at), "let"));
    let colon = start.and_then(|start| (start..equals).find(|&at| is_punct(trees.get(at), ':')));
    match (colon, equals.checked_sub(1)) {
        (Some(colon), Some(equals)) if is_punct(trees.get(equals), '=') && colon < equals => {
            text(&trees[colon + 1..equals])
        }
        _ => String::new(),
    }
}

/// The types of the values bound by the `.bind(…)`s `trees` starts with.
fn binds(trees: &[TokenTree]) -> Vec<Option<&'static str>> {
    trees
        .chunks(3)
        .map_while(|call| {
            let value = is_punct(call.first(), '.')
                .then(|| is_ident(call.get(1), "bind"))
                .filter(|&bind| bind)
                .and_then(|_| group(call.get(2), Delimiter::Parenthesis))?;
            Some(kind(&value.stream().to_string().replace(' ', "")))
        })
        .collect()
}

/// The type of the value `source` binds, where it says so itself. Every integer
/// is bound as a BIGINT.
fn kind(source: &str) -> Option<&'static str> {
    if source.starts_with("i32::from(") || source.starts_with("i64::from(") {
        Some("bigint")
    } else if ["true", "false"].contains(&source) {
        Some("boolean")
    } else if source.starts_with('"') || source.ends_with(".to_string()") {
        Some("text")
    } else {
        None
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Statements that do not pass a check, with the reason, by file and SQLite text.
type Listed = BTreeMap<(String, String), String>;

fn data(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(file)
}

/// Whether to write the files of `data` anew instead of comparing with them.
fn updates() -> bool {
    std::env::var_os("FERROFIN_UPDATE_STATEMENTS").is_some()
}

fn read_list(file: &str) -> Listed {
    let text = std::fs::read_to_string(data(file)).unwrap_or_default();
    let (mut source, mut cause) = ("", "");
    let mut listed = Listed::new();
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("# ") {
            source = name;
        } else if let Some(reason) = line.strip_prefix("- ") {
            cause = reason;
        } else if let Some(statement) = line.strip_prefix("  ") {
            listed.insert((source.to_owned(), statement.to_owned()), cause.to_owned());
        }
    }
    listed
}

fn write_list(file: &str, listed: &Listed) {
    let mut lines = Vec::new();
    let mut source = "";
    for ((name, statement), cause) in listed {
        if name != source {
            source = name;
            lines.push(format!("\n# {name}"));
        }
        lines.push(format!("- {cause}\n  {statement}"));
    }
    write(file, &lines);
}

/// Writes one of the files of `data`.
fn write(file: &str, lines: &[String]) {
    let mut text = lines.join("\n").trim_start().to_owned();
    if !text.is_empty() {
        text.push('\n');
    }
    std::fs::write(data(file), text).expect("write the file");
}

/// Fails with `problems`, one per line, if there are any.
fn report(problems: &[String], what_to_do: &str) {
    assert!(
        problems.is_empty(),
        "{} problem(s):\n  {}\n\n{what_to_do}",
        problems.len(),
        problems.join("\n  ")
    );
}

/// How to write the files of `data` anew.
const UPDATE: &str = "FERROFIN_UPDATE_STATEMENTS=1 cargo nextest run -j1 -p ferrofin-db --test \
                      postgres_texts";

#[test]
fn every_call_says_its_text_or_is_listed() {
    let mut chosen: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for call in Sources::read().calls() {
        if call.text.is_none() && !call.is_built {
            chosen.entry(call.file).or_default().push(call.line);
        }
    }
    let mut problems = Vec::new();
    for &(file, count) in CHOSEN_AT_RUN_TIME {
        let lines = chosen.remove(file).unwrap_or_default();
        if lines.len() != count {
            problems.push(format!(
                "{file}: {} such call(s) on lines {lines:?}, {count} in CHOSEN_AT_RUN_TIME",
                lines.len()
            ));
        }
    }
    for (file, lines) in chosen {
        problems.push(format!(
            "{file}: on lines {lines:?}, none in CHOSEN_AT_RUN_TIME"
        ));
    }
    report(
        &problems,
        "Only the running program has the text of these calls. Pass it as a literal, a `const` or \
         a `concat!`, so that this test can read it. If the call chooses between texts, make sure \
         a test runs each and correct the count in CHOSEN_AT_RUN_TIME.",
    );
}

/// A text can reach a statement on a way the reader does not know, through a new
/// function for example. This counts from the other side.
#[test]
fn every_text_that_starts_like_a_statement_belongs_to_a_call() {
    let sources = Sources::read();
    let run: HashSet<String> = sources
        .found_calls()
        .iter()
        .flat_map(|call| [&call.text, &call.by_hand])
        .flatten()
        .map(|text| one_line(text))
        .collect();
    let mut problems = Vec::new();
    let mut unused: Vec<_> = NO_CALL_FOUND.iter().collect();
    for (file, trees) in &sources.files {
        if SQLITE_ONLY.contains(&file.as_str()) {
            continue;
        }
        for Text {
            line,
            sql,
            is_piece,
        } in statement_texts(trees)
        {
            let text = one_line(&sql);
            if run.contains(&text) || is_piece && run.iter().any(|whole| whole.contains(&text)) {
                continue;
            }
            match entry(NO_CALL_FOUND, file, &sql) {
                Some(entry) => unused.retain(|other| *other != entry),
                None => problems.push(format!("{file}:{line}: {text}")),
            }
        }
    }
    for (file, text, _) in unused {
        problems.push(format!("{file}: gone, or a call runs it now: {text}"));
    }
    report(
        &problems,
        "The reader finds no call for these texts, so nothing checks them for PostgreSQL. Pass the \
         text to `sql::query…` itself or through a function of the same file, or list it in \
         NO_CALL_FOUND with the reason.",
    );
}

/// Whether the text by hand is a `SELECT`, which takes no write lock, and SQLite's
/// is none. `On::of` in `sql/postgres.rs` tells one the same way.
fn is_select_for_another(call: &Call) -> bool {
    let is_select = |text: &Option<String>| {
        let word = text.as_deref().and_then(|text| text.trim_start().get(..6));
        word.is_some_and(|word| word.eq_ignore_ascii_case("SELECT"))
    };
    is_select(&call.by_hand) && !is_select(&call.text)
}

#[test]
fn every_text_written_by_hand_is_listed() {
    let mut problems = Vec::new();
    let mut unlocked = Vec::new();
    let mut unused: Vec<_> = BY_HAND.iter().collect();
    for call in Sources::read().calls() {
        let Some(text) = call.text.as_deref().filter(|_| call.by_hand.is_some()) else {
            continue;
        };
        if is_select_for_another(&call) {
            unlocked.push(format!("{}:{}: {}", call.file, call.line, one_line(text)));
        }
        match entry(BY_HAND, &call.file, text) {
            Some(entry) => unused.retain(|other| *other != entry),
            None => problems.push(format!("{}:{}: {}", call.file, call.line, one_line(text))),
        }
    }
    for (file, text, _) in unused {
        problems.push(format!("{file}: gone, or has no such text now: {text}"));
    }
    report(
        &problems,
        "These statements say PostgreSQL's text themselves (`on_postgres`), and nothing keeps it the \
         same as SQLite's. Write one text that both run if you can, or list it in BY_HAND with the \
         reason.",
    );
    report(
        &unlocked,
        "PostgreSQL's text of these statements starts with SELECT and SQLite's does not. A SELECT runs \
         without the write lock, so if it writes, start it with a `WITH`.",
    );
}

#[test]
fn every_statement_is_rendered_as_the_snapshot_says() {
    let calls = Sources::read().calls();
    assert!(!calls.is_empty(), "no statement found in the sources");

    let pending = read_list(PENDING);
    let mut still_pending = Listed::new();
    let mut problems = Vec::new();
    let mut snapshot = Vec::new();
    let mut seen = HashSet::new();
    let mut file = "";
    for call in &calls {
        let Some(text) = &call.text else { continue };
        if call.file != file {
            file = &call.file;
            seen.clear();
            snapshot.push(format!("\n# {file}"));
        }
        let rendered = call.on_postgres(text);
        let listed = pending.get_key_value(&(call.file.clone(), one_line(text)));
        if let Some((statement, cause)) = listed {
            match &rendered {
                Err(error) => {
                    still_pending.insert(statement.clone(), error.cause.clone());
                }
                Ok(_) if cause.starts_with(REJECTED) => {
                    still_pending.insert(statement.clone(), cause.clone());
                }
                Ok(_) => {}
            }
        }
        match rendered {
            Ok(postgres) if seen.insert((text, &call.by_hand)) => {
                snapshot.push(match &call.by_hand {
                    Some(by_hand) => format!("(by hand) {}", one_line(by_hand)),
                    None => postgres,
                });
            }
            Err(error) if listed.is_none() => {
                problems.push(format!("{file}:{}: {error}", call.line));
            }
            _ => {}
        }
    }
    report(
        &problems,
        "PostgreSQL cannot run these statements. Write them another way, or add a rule to \
         crates/ferrofin-db/src/sql/render/rules.rs.",
    );
    if updates() {
        write_list(PENDING, &still_pending);
        write(SNAPSHOT, &snapshot);
        return;
    }
    let done = pending
        .iter()
        .filter(|(statement, cause)| still_pending.get(*statement) != Some(*cause))
        .map(|((file, text), cause)| format!("{file}: {text} ({cause})"));
    report(
        &done.collect::<Vec<_>>(),
        &format!(
            "These statements are gone, render now, or fail for another reason. Bring \
             data/{PENDING} up to date:\n  {UPDATE}"
        ),
    );
    compare_with_snapshot(&snapshot.join("\n"));
}

/// Fails with the lines the snapshot has and `now` has not, and the reverse.
fn compare_with_snapshot(now: &str) {
    let committed = std::fs::read_to_string(data(SNAPSHOT)).unwrap_or_default();
    let (old, new) = (committed.trim(), now.trim());
    let only_in = |these: &str, others: &str, sign: &str| -> Vec<String> {
        let others: HashSet<&str> = others.lines().collect();
        let only = these.lines().filter(|line| !others.contains(line));
        only.map(|line| format!("{sign} {line}")).collect()
    };
    let mut changed = only_in(old, new, "-");
    changed.extend(only_in(new, old, "+"));
    if changed.is_empty() && old != new {
        changed.push("the order of the statements".to_owned());
    }
    report(
        &changed,
        &format!(
            "PostgreSQL's text of these statements changed (`-` was, `+` is). Read it, then write \
             data/{SNAPSHOT} again:\n  {UPDATE}"
        ),
    );
}

/// The reader's own cases: what it finds, and what it leaves out.
#[test]
fn the_reader_finds_what_a_call_runs() {
    let source = r#"
        const ONE: &str = "SELECT 1"; const TWO: &str = "SELECT 2";
        macro_rules! columns { () => { "a, b" }; }
        fn f() {
            let rows: Vec<(String, i64)> = sql::query_as("SELECT 'a?', 2").bind(1).fetch();
            crate::sql::query_scalar::<(Option<i64>,)>(ONE);
            sql::query(concat!("SELECT ", columns!(), " FROM \"t\"")).bind(i64::from(x)).bind(y);
            { const ONE: &str = "SELECT 'near'"; ferrofin_db::sql::query(ONE); }
            sql::query(text);
            for each in ["DELETE FROM a", "DELETE FROM b"] { sql::query(each); } for each in [ONE, TWO] { sql::query(each); }
            let which = match x { 1 => "SELECT 1", "x" => ONE, _ => "SELECT 3" };
            sql::query(which);
            sql::query(chosen(x));
            sql::query(sql::AssertSqlSafe(format!("SELECT {x}")));
            let mut n: i64 = 0; n += sql::query("SELECT 6").execute();
            self.run("a", "SELECT 7"); Self::run(ONE, chosen(x));
            public("SELECT 9"); vec![sql::query("SELECT 10"), sql::query_as::<Row>("SELECT 11"), sql::query(ONE)];
        }
        fn chosen(x: bool) -> &'static str { if x { "SELECT 4" } else { "SELECT 5" } }
        fn run(&self, name: &str, text: &'static str) -> R { sql::query_as::<Row>(text).bind(1) }
        pub fn public(text: &'static str) { sql::query(text); }
        #[cfg(test)]
        mod tests { fn g() { sql::query("SELECT 'test'"); } }
        #[cfg(all(test, unix))]
        mod more;
    "#;
    let mut test_modules = Vec::new();
    let trees = without_tests(source.parse().expect("Rust"), &mut test_modules);
    assert_eq!(test_modules, ["more"]);
    let sources = Sources {
        names: Vec::new(),
        files: BTreeMap::from([("a.rs".to_owned(), trees)]),
    };
    let found: Vec<_> = sources
        .calls()
        .into_iter()
        .map(|call| (call.line, call.text, call.result, call.binds, call.is_built))
        .collect();
    let text = |text: &str| Some(text.to_owned());
    assert_eq!(
        found,
        [
            (
                5,
                text("SELECT 'a?', 2"),
                "Vec<(String,i64)>".to_owned(),
                vec![None],
                false
            ),
            (
                6,
                text("SELECT 1"),
                "(Option<i64>,)".to_owned(),
                vec![],
                false
            ),
            (
                7,
                text(r#"SELECT a, b FROM "t""#),
                String::new(),
                vec![Some("bigint"), None],
                false
            ),
            (8, text("SELECT 'near'"), String::new(), vec![], false),
            (9, None, String::new(), vec![], false),
            (10, text("DELETE FROM a"), String::new(), vec![], false),
            (10, text("DELETE FROM b"), String::new(), vec![], false),
            (10, text("SELECT 1"), String::new(), vec![], false),
            (10, text("SELECT 2"), String::new(), vec![], false),
            (12, text("SELECT 1"), String::new(), vec![], false),
            (12, text("SELECT 1"), String::new(), vec![], false),
            (12, text("SELECT 3"), String::new(), vec![], false),
            (13, text("SELECT 4"), String::new(), vec![], false),
            (13, text("SELECT 5"), String::new(), vec![], false),
            (14, None, String::new(), vec![], true),
            (15, text("SELECT 6"), String::new(), vec![], false),
            (16, text("SELECT 7"), "Row".to_owned(), vec![None], false),
            (16, text("SELECT 4"), "Row".to_owned(), vec![None], false),
            (16, text("SELECT 5"), "Row".to_owned(), vec![None], false),
            (17, text("SELECT 10"), String::new(), vec![], false),
            (17, text("SELECT 11"), "Row".to_owned(), vec![], false),
            (17, text("SELECT 1"), String::new(), vec![], false),
            (21, None, String::new(), vec![], false),
        ]
    );
}

/// The statement calls of a source.
fn calls_in(source: &str) -> Vec<Call> {
    let trees = source.parse::<TokenStream>().expect("Rust");
    let files = BTreeMap::from([("a.rs".to_owned(), trees.into_iter().collect())]);
    let names = Vec::new();
    Sources { files, names }.calls()
}

#[test]
fn a_text_written_by_hand_goes_with_its_call() {
    let calls = calls_in(
        r#"sql::query_as::<Row>("SELECT ?1").on_postgres("SELECT $1").bind(true).bind(x);
           sql::query("SELECT 2").bind(1);"#,
    );
    let found: Vec<_> = calls
        .iter()
        .map(|call| (call.by_hand.as_deref(), &call.binds[..]))
        .collect();
    let bound = [Some("boolean"), None];
    assert_eq!(found, [(Some("SELECT $1"), &bound[..]), (None, &[None])]);
}

#[test]
fn a_select_by_hand_for_a_statement_that_writes_is_found() {
    let calls = calls_in(
        r#"
        sql::query("UPDATE t SET a = 1").on_postgres("select setval('s', 1)");
        sql::query("WITH x AS (SELECT 1) DELETE FROM t").on_postgres("SELECT(1)");
        sql::query("UPDATE t SET a = 1").on_postgres("WITH x AS (SELECT 1) SELECT 1");
        sql::query("SELECT a FROM t").on_postgres("SELECT b FROM t");
        sql::query("UPDATE t SET a = 1");
        "#,
    );
    let found: Vec<bool> = calls.iter().map(is_select_for_another).collect();
    assert_eq!(found, [true, true, false, false, false]);
}

/// One that the reader would miss stops the test instead.
#[test]
#[should_panic(expected = "a.rs:1: call `on_postgres` on `sql::query…(…)` itself")]
fn a_text_written_by_hand_comes_before_the_binds() {
    calls_in(r#"sql::query("SELECT ?1").bind(1).on_postgres("SELECT $1");"#);
}

/// What counts as a statement's text, wherever it stands.
#[test]
fn a_text_that_starts_like_a_statement_is_found() {
    let source = r#"
        const A: &str = "SELECT 1";
        other::run(x, &["  DELETE  FROM a"]); sqlx::query_as::<_, (i64, A)>("SELECT 0").bind("PRAGMA a");
        macro_rules! head { () => { "WITH a AS (" }; }
        const B: &str = concat!(head!(), "SELECT 2");
        let c = format!("SELECT {x}"); let mut d = String::from("SELECT 3"); d.push_str("SELECT 4");
        let e = String::from("SELECT 5"); let f = ["SELECT 6".to_owned()]; QueryBuilder::new("SELECT 7");
        warn("SELECTED"); warn("no SELECT 8"); word("SELECT"); Other::new("SELECT 9");
    "#;
    let trees: Vec<TokenTree> = source
        .parse::<TokenStream>()
        .expect("Rust")
        .into_iter()
        .collect();
    let texts = statement_texts(&trees);
    let found: Vec<_> = texts
        .iter()
        .map(|text| (text.line, text.sql.as_str(), text.is_piece))
        .collect();
    assert_eq!(
        found,
        [
            (2, "SELECT 1", false),
            (3, "  DELETE  FROM a", false),
            (3, "PRAGMA a", false),
            (4, "WITH a AS (", true),
            (5, "SELECT 2", true),
            (7, "SELECT 5", false),
            (7, "SELECT 6", false),
            (8, "SELECT 9", false),
        ]
    );
}
