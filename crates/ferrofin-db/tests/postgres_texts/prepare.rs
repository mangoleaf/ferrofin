//! Whether PostgreSQL takes each rendered text, with the types of the values its
//! call binds, and answers with the types the call reads.

use std::collections::BTreeMap;

use ferrofin_db::sql::render;
use ferrofin_db::test_support::postgres::TestServer;
use proc_macro2::{Delimiter, Group, TokenTree};
use sqlx::postgres::{PgColumn, PgConnection, PgDatabaseError, PgErrorPosition, PgTypeInfo};
use sqlx::{
    Column as _, Connection as _, Executor as _, SqlSafeStr as _, Statement as _, TypeInfo as _,
};

use super::{
    Call, Listed, PENDING, REJECTED, Sources, UPDATE, calls_in, group, is_ident, is_punct,
    one_line, read_list, report, updates, write_list,
};

/// The statements PostgreSQL runs and whose rows sqlx cannot read yet.
const UNDECODED: &str = "postgres_undecoded.txt";

/// A `struct` that sqlx reads a row into, or a `type` that may stand for one.
pub(super) struct RowType {
    file: String,
    line: usize,
    name: String,
    is: Shape,
}

enum Shape {
    Fields(Vec<Field>),
    Alias(String),
}

struct Field {
    column: String,
    /// The type sqlx decodes the column as.
    kind: String,
    /// Whether it stands for the fields of another row type.
    is_flattened: bool,
    /// Whether the statement may leave it out.
    may_be_missing: bool,
}

/// A column a call reads.
#[derive(Debug, PartialEq)]
struct Wanted {
    /// `None` where its place counts.
    name: Option<String>,
    /// The type sqlx decodes it as.
    kind: String,
    may_be_missing: bool,
}

impl Wanted {
    /// The next column, as `kind`.
    fn next(kind: &str) -> Self {
        Self {
            name: None,
            kind: kind.to_owned(),
            may_be_missing: false,
        }
    }
}

/// The Rust types a column is decoded as, and what PostgreSQL calls the columns
/// that sqlx decodes as each. sqlx takes no other, a narrower one included.
const DECODED: &[(&str, &[&str])] = &[
    ("String", &["TEXT", "VARCHAR", "NAME"]),
    ("DateTimeText", &["TEXT"]),
    ("NonEmptyText", &["TEXT"]),
    ("NotNullDateTimeText", &["TEXT"]),
    ("NonNilGuid", &["TEXT"]),
    ("Vec<u8>", &["BYTEA"]),
    ("bool", &["BOOL"]),
    ("i32", &["INT4"]),
    ("i64", &["INT8"]),
    ("f64", &["FLOAT8"]),
    ("FiniteReal", &["FLOAT8"]),
];

/// The source of `trees` without spaces.
fn source(trees: &[TokenTree]) -> String {
    let text: String = trees.iter().map(ToString::to_string).collect();
    text.replace(' ', "")
}

/// What the attribute in `brackets` says, in the pieces between its commas, when it
/// is one of `name`'s: `rename="a"` and `default` of `sqlx(rename = "a", default)`.
/// A doc comment is an attribute too.
fn attribute(brackets: &TokenTree, name: &str) -> Vec<String> {
    let text = source(std::slice::from_ref(brackets));
    let inside = text
        .strip_prefix(&format!("[{name}("))
        .and_then(|text| text.strip_suffix(")]"));
    let pieces = inside.into_iter().flat_map(|text| text.split(','));
    pieces.map(str::to_owned).collect()
}

/// The type a value of `kind` is decoded as: without what sqlx takes off itself
/// (`Vec` of rows, `Option`) and the paths of the names.
fn decoded(mut kind: &str) -> &str {
    loop {
        let name = kind.split(['<', '(']).next().unwrap_or_default();
        kind = &kind[name.rfind("::").map_or(0, |path| path + 2)..];
        let inner = ["Vec<", "Option<"]
            .iter()
            .find_map(|outer| kind.strip_prefix(outer)?.strip_suffix('>'));
        match inner {
            Some(inner) if inner != "u8" => kind = inner,
            _ => return kind,
        }
    }
}

/// The columns a call reads as `kind`, `None` when no row type is named that.
/// `at` is the call's file and line.
fn wanted(row_types: &[RowType], kind: &str, at: (&str, usize)) -> Option<Vec<Wanted>> {
    let kind = decoded(kind);
    if DECODED.iter().any(|&(decoded, _)| decoded == kind) {
        return Some(vec![Wanted::next(kind)]);
    }
    if let Some(columns) = kind
        .strip_prefix('(')
        .and_then(|kind| kind.strip_suffix(')'))
    {
        // No column is a tuple or has two type parameters.
        let columns = columns.split(',').filter(|column| !column.is_empty());
        return Some(
            columns
                .map(|column| Wanted::next(decoded(column)))
                .collect(),
        );
    }
    let named = |same_file: bool| {
        let named = row_types.iter().filter(move |row| row.name == kind);
        named.filter(move |row| (row.file == at.0) == same_file)
    };
    // Of two with one name in a file, the one in the function of the call.
    let row = named(true)
        .rfind(|row| row.line <= at.1)
        .or_else(|| named(true).next())
        .or_else(|| named(false).next())?;
    match &row.is {
        Shape::Alias(kind) => wanted(row_types, kind, at),
        Shape::Fields(fields) => Some(columns(row_types, fields)),
    }
}

fn columns(row_types: &[RowType], fields: &[Field]) -> Vec<Wanted> {
    let mut found = Vec::new();
    for field in fields {
        let kind = decoded(&field.kind);
        let inner = row_types.iter().find(|row| row.name == kind);
        match inner.map(|row| &row.is) {
            Some(Shape::Fields(inner)) if field.is_flattened => {
                found.extend(columns(row_types, inner));
            }
            _ => found.push(Wanted {
                name: Some(field.column.clone()),
                kind: kind.to_owned(),
                may_be_missing: field.may_be_missing,
            }),
        }
    }
    found
}

/// Adds the `FromRow` structs and the `type`s among `trees`, those inside a block
/// included.
pub(super) fn add_row_types(file: &str, trees: &[TokenTree], found: &mut Vec<RowType>) {
    let mut derived = Vec::new();
    let mut by_sqlx = Vec::new();
    for (at, tree) in trees.iter().enumerate() {
        if let TokenTree::Group(inner) = tree {
            if inner.delimiter() == Delimiter::Bracket
                && is_punct(trees.get(at.wrapping_sub(1)), '#')
            {
                derived.extend(attribute(tree, "derive"));
                by_sqlx.extend(attribute(tree, "sqlx"));
            } else if inner.delimiter() == Delimiter::Brace {
                let inside: Vec<TokenTree> = inner.stream().into_iter().collect();
                add_row_types(file, &inside, found);
            }
        }
        if is_punct(Some(tree), ';') || group(Some(tree), Delimiter::Brace).is_some() {
            derived.clear();
            by_sqlx.clear();
        }
        let is = if is_ident(Some(tree), "struct")
            && derived.iter().any(|name| name.ends_with("FromRow"))
            && let Some(body) = group(trees.get(at + 2), Delimiter::Brace)
        {
            let in_pascal_case = by_sqlx.iter().any(|a| a == r#"rename_all="PascalCase""#);
            Shape::Fields(fields(body, in_pascal_case))
        } else if is_ident(Some(tree), "type")
            && is_punct(trees.get(at + 2), '=')
            && let Some(end) = (at..trees.len()).find(|&end| is_punct(trees.get(end), ';'))
        {
            Shape::Alias(source(&trees[at + 3..end]))
        } else {
            continue;
        };
        found.push(RowType {
            file: file.to_owned(),
            line: tree.span().start().line,
            name: trees[at + 1].to_string(),
            is,
        });
    }
}

fn fields(body: &Group, in_pascal_case: bool) -> Vec<Field> {
    let trees: Vec<TokenTree> = body.stream().into_iter().collect();
    let mut found = Vec::new();
    let mut attributes = Vec::new();
    let mut at = 0;
    while at < trees.len() {
        if is_punct(trees.get(at), '#') {
            attributes.extend(attribute(&trees[at + 1], "sqlx"));
            at += 2;
            continue;
        }
        if !is_punct(trees.get(at + 1), ':') {
            // `pub`, `(crate)`
            at += 1;
            continue;
        }
        let mut depth = 0;
        let end = (at + 2..trees.len())
            .find(|&at| {
                depth += i32::from(is_punct(trees.get(at), '<'));
                depth -= i32::from(is_punct(trees.get(at), '>'));
                depth == 0 && is_punct(trees.get(at), ',')
            })
            .unwrap_or(trees.len());
        let value = |key: &str| {
            attributes.iter().find_map(|attribute| {
                let value = attribute.strip_prefix(key)?.strip_prefix("=\"")?;
                value.strip_suffix('"').map(str::to_owned)
            })
        };
        let is = |word: &str| attributes.iter().any(|attribute| attribute == word);
        let name = trees[at].to_string().trim_start_matches("r#").to_owned();
        let in_pascal: String = name
            .split('_')
            .map(|word| {
                let mut letters = word.chars();
                let first = letters.next().map(|first| first.to_ascii_uppercase());
                first.into_iter().chain(letters).collect::<String>()
            })
            .collect();
        found.push(Field {
            column: value("rename").unwrap_or(if in_pascal_case { in_pascal } else { name }),
            kind: value("try_from").unwrap_or_else(|| source(&trees[at + 2..end])),
            is_flattened: is("flatten"),
            may_be_missing: is("default"),
        });
        attributes.clear();
        at = end + 1;
    }
    found
}

/// Prepares `text` as sqlx does, with the types of the values the call binds, and
/// returns the columns of its rows.
///
/// Where the source does not say a type, PostgreSQL works it out from the
/// statement, and [`other_type`] corrects it where it cannot: such a statement
/// passes when there is a type it runs with.
async fn prepare(
    connection: &mut PgConnection,
    text: &str,
    binds: &[Option<&'static str>],
) -> Result<Vec<PgColumn>, String> {
    let unknown = || PgTypeInfo::with_name("unknown");
    let mut types: Vec<PgTypeInfo> = binds
        .iter()
        .map(|bind| bind.map_or_else(unknown, PgTypeInfo::with_name))
        .collect();
    let mut declared: Vec<usize> = (1..=binds.len())
        .filter(|&n| binds[n - 1].is_some())
        .collect();
    loop {
        let sql = sqlx::AssertSqlSafe(text.to_owned()).into_sql_str();
        let error = match (&mut *connection).prepare_with(sql, &types).await {
            Ok(statement) => return Ok(statement.columns().to_vec()),
            Err(error) => error,
        };
        let Some(database_error) = error.as_database_error() else {
            panic!("{text}: {error}");
        };
        let error = database_error.downcast_ref::<PgDatabaseError>();
        let operator = match error.position() {
            Some(PgErrorPosition::Original(operator)) => Some(operator),
            _ => None,
        };
        let corrected = other_type(text, error.message(), operator);
        let Some((number, kind)) = corrected.filter(|(number, _)| !declared.contains(number))
        else {
            return Err(error.message().to_owned());
        };
        // `text` is a guess, which the next error may correct.
        if kind != "text" {
            declared.push(number);
        }
        if number > types.len() {
            types.resize_with(number, unknown);
        }
        types[number - 1] = PgTypeInfo::with_name(kind);
    }
}

/// The parameter whose type PostgreSQL did not find, and its type, from what it
/// says about `text` and about the operator at a character of it, counted from 1.
///
/// It finds none for a parameter that nothing says anything about or that it sees
/// in `$1 IS NULL` first. That is a text here, as most binds are, unless the
/// server then has no operator for `"Column" = $1`.
fn other_type(text: &str, message: &str, operator: Option<usize>) -> Option<(usize, &'static str)> {
    let number = |text: &str| -> Option<usize> {
        let end = text
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len());
        text[..end].parse().ok()
    };
    if let Some(rest) = message.strip_prefix("could not determine data type of parameter $") {
        return Some((number(rest)?, "text"));
    }
    let types = message.strip_prefix("operator does not exist: ")?;
    let kind = ["bigint", "integer", "boolean", "double precision"]
        .into_iter()
        .find(|kind| types.starts_with(kind) && types.ends_with(" text"))
        // Every integer is bound as a BIGINT.
        .map(|kind| if kind == "integer" { "bigint" } else { kind })?;
    let after: String = text.chars().skip(operator? - 1).collect();
    let (between, parameter) = after.split_once('$')?;
    let is_next = between
        .chars()
        .all(|c| c.is_ascii_alphabetic() || " =<>".contains(c));
    Some((number(parameter).filter(|_| is_next)?, kind))
}

/// What sqlx would not decode of the `wanted` columns.
fn misread(wanted: &[Wanted], columns: &[PgColumn]) -> Option<String> {
    let problems = wanted.iter().enumerate().filter_map(|(at, wanted)| {
        let Wanted { name, kind, .. } = wanted;
        let column = match name {
            Some(name) => columns.iter().find(|column| column.name() == name),
            None => columns.get(at),
        };
        let name = name.clone().unwrap_or_else(|| (at + 1).to_string());
        let Some(column) = column else {
            return (!wanted.may_be_missing).then(|| format!("no column {name}"));
        };
        let found = column.type_info().name();
        let takes = DECODED.iter().find(|&(decoded, _)| decoded == kind);
        (!takes.is_some_and(|(_, types)| types.contains(&found)))
            .then(|| format!("column {name} is {found}, read as {kind}"))
    });
    let problems: Vec<String> = problems.collect();
    (!problems.is_empty()).then(|| problems.join("; "))
}

/// Whether PostgreSQL runs `postgres` for the call: its error, or else what sqlx
/// would not decode of the rows.
pub(super) async fn check(
    connection: &mut PgConnection,
    row_types: &[RowType],
    call: &Call,
    postgres: &str,
) -> Result<Option<String>, String> {
    // The statement cache goes by the text alone.
    let cleared = connection.clear_cached_statements().await;
    cleared.expect("forget the last statement");
    let columns = prepare(connection, postgres, &call.binds).await?;
    if call.result.is_empty() {
        return Ok(None);
    }
    let Call { file, line, .. } = call;
    let Some(wanted) = wanted(row_types, &call.result, (file, *line)) else {
        let unknown = format!("this test does not know the row type {}", call.result);
        return Ok(Some(unknown));
    };
    Ok(misread(&wanted, &columns))
}

/// How many calls say what they read a row as, in the call or its `let`. Those that
/// leave it to the function's own type are prepared and not compared.
const COMPARED_AT_LEAST: usize = 170;

/// Needs the server that `FERROFIN_TEST_DATABASE_URL` names.
#[tokio::test]
async fn every_statement_prepares_and_reads_as_its_type() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let pools = database.connect().await;
    let mut connection = pools.read.acquire().await.expect("a connection");
    let sources = Sources::read();
    let mut row_types = Vec::new();
    for (file, trees) in &sources.files {
        add_row_types(file, trees, &mut row_types);
    }

    let (mut rejected, mut undecoded) = (Listed::new(), Listed::new());
    let mut lines = BTreeMap::new();
    let mut compared = 0;
    let mut needless = Vec::new();
    for call in sources.calls() {
        let Some(text) = &call.text else { continue };
        let Ok(postgres) = call.on_postgres(text) else {
            continue;
        };
        if call.by_hand.is_some()
            && let Ok(rendered) = render(text)
            && let Ok(None) = check(&mut connection, &row_types, &call, &rendered).await
        {
            needless.push(format!("{}:{}: {}", call.file, call.line, one_line(text)));
        }
        compared += usize::from(!call.result.is_empty());
        let (list, cause) = match check(&mut connection, &row_types, &call, &postgres).await {
            Err(error) => (&mut rejected, format!("{REJECTED}{error}")),
            Ok(Some(misread)) => (&mut undecoded, misread),
            Ok(None) => continue,
        };
        let statement = (call.file, one_line(text));
        lines.entry(statement.clone()).or_insert(call.line);
        list.insert(statement, cause);
    }
    assert!(
        compared >= COMPARED_AT_LEAST,
        "the reader finds the row type of only {compared} calls"
    );
    report(
        &needless,
        "PostgreSQL runs the text the renderer makes of these statements. Take their `on_postgres` \
         away: a second text is the last resort.",
    );
    let mut problems = Vec::new();
    for (list, found, is_rejected) in [(PENDING, rejected, true), (UNDECODED, undecoded, false)] {
        let mut listed = read_list(list);
        // The other reasons on the first list are the renderer's.
        let is_done = |statement: &_, cause: &String| {
            cause.starts_with(REJECTED) == is_rejected && !found.contains_key(statement)
        };
        for (statement, cause) in &found {
            if !listed.contains_key(statement) {
                let (file, text) = statement;
                problems.push(format!("{file}:{}: {cause}\n    {text}", lines[statement]));
            }
        }
        if updates() {
            listed.retain(|statement, cause| !is_done(statement, cause));
            write_list(list, &listed);
        }
        let done = listed
            .iter()
            .filter(|(statement, cause)| is_done(statement, cause));
        problems.extend(done.map(|((file, text), _)| {
            format!("{file}: passes, or is gone. Take it off data/{list}:\n    {text}")
        }));
    }
    report(
        &problems,
        &format!(
            "PostgreSQL cannot run the statements with a line, or answers with another type than the \
             source reads: correct them. To take the others off the lists:\n  {UPDATE}"
        ),
    );
}

#[test]
fn the_columns_of_a_row_type_are_found() {
    let source = r#"
        /// Not one that derives FromRow.
        struct Other { a: i64 }
        #[derive(Debug, sqlx::FromRow)]
        #[sqlx(rename_all = "PascalCase")]
        pub(crate) struct Row {
            /// Whether this is the default, not to flatten.
            pub is_default: bool,
            #[sqlx(rename = "seq", default)]
            number: Option<i64>,
            #[sqlx(try_from = "String")]
            pub r#type: Kind,
            data: std::option::Option<Vec<u8>>,
            #[sqlx(flatten)]
            inner: Inner,
        }
        type Rows = Vec<Row>;
        fn f() { #[derive(FromRow)] struct Inner { at: Option<entities::DateTimeText> } }
    "#;
    let trees = source.parse::<proc_macro2::TokenStream>().expect("Rust");
    let trees: Vec<TokenTree> = trees.into_iter().collect();
    let mut row_types = Vec::new();
    add_row_types("a.rs", &trees, &mut row_types);
    let named = |name: &str, kind: &str, may_be_missing| Wanted {
        name: Some(name.to_owned()),
        kind: kind.to_owned(),
        may_be_missing,
    };
    let row = [
        named("IsDefault", "bool", false),
        named("seq", "i64", true),
        named("Type", "String", false),
        named("Data", "Vec<u8>", false),
        named("at", "DateTimeText", false),
    ];
    let wanted = |kind| wanted(&row_types, kind, ("a.rs", 1));
    assert_eq!(wanted("Rows").as_deref(), Some(&row[..]));
    assert_eq!(wanted("Option<super::Row>").as_deref(), Some(&row[..]));
    assert_eq!(wanted("Other"), None);
    let pair = [Wanted::next("i64"), Wanted::next("String")];
    assert_eq!(
        wanted("Vec<(i64,Option<String>)>").as_deref(),
        Some(&pair[..])
    );
    assert_eq!(wanted("(bool,)"), Some(vec![Wanted::next("bool")]));
}

#[test]
fn the_type_of_a_parameter_is_read_from_the_error() {
    let undetermined = "could not determine data type of parameter $12";
    assert_eq!(
        other_type("SELECT $12", undetermined, None),
        Some((12, "text"))
    );
    let compared = "operator does not exist: bigint = text";
    let text = r#"SELECT 'é' WHERE "n" = $2"#;
    assert_eq!(other_type(text, compared, Some(22)), Some((2, "bigint")));
    let compared = "operator does not exist: integer = text";
    assert_eq!(other_type(text, compared, Some(22)), Some((2, "bigint")));
    // Two columns, a parameter further on.
    let text = r#"SELECT 'é' WHERE "n" = "t" AND "t" = $2"#;
    assert_eq!(other_type(text, compared, Some(22)), None);
    assert_eq!(other_type(text, "syntax error", Some(1)), None);
}

/// A statement the server does not know, one that binds another type than the
/// column's and one that reads another each fail.
#[tokio::test]
async fn a_wrong_type_fails_the_check() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let pools = database.connect().await;
    let mut connection = pools.read.acquire().await.expect("a connection");
    let calls = calls_in(
        r#"
        sql::query_scalar::<i64>("SELECT COUNT(*) FROM \"Users\" WHERE ?1 IS NULL OR \"Id\" = ?1").bind(x);
        sql::query_scalar::<i64>("SELECT 1 + \"InternalId\" FROM \"Users\" WHERE ?1 IS NULL OR \"InternalId\" = ?1").bind(x);
        sql::query_scalar::<bool>("SELECT \"EnableAutoLogin\" FROM \"Users\"");
        sql::query_scalar::<i64>("SELECT \"EnableAutoLogin\" FROM \"Users\"");
        sql::query("UPDATE \"Users\" SET \"EnableAutoLogin\" = ?1").bind(true);
        sql::query("UPDATE \"Users\" SET \"EnableAutoLogin\" = ?1").bind(i64::from(x));
        sql::query("SELECT nothing");
        "#,
    );
    let mut answers = Vec::new();
    for call in &calls {
        let text = call.text.as_deref().and_then(|text| render(text).ok());
        let text = text.expect("rendered");
        answers.push(match check(&mut connection, &[], call, &text).await {
            Ok(None) => "passes".to_owned(),
            Ok(Some(misread)) => misread,
            Err(error) => error,
        });
    }
    assert_eq!(
        answers,
        [
            "passes",
            "passes",
            "passes",
            "column 1 is BOOL, read as i64",
            "passes",
            r#"column "EnableAutoLogin" is of type boolean but expression is of type bigint"#,
            r#"column "nothing" does not exist"#,
        ]
    );
}
