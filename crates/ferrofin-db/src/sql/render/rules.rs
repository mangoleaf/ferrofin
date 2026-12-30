//! The rules that turn SQLite's text into PostgreSQL's.
//!
//! Each reads the statement's tokens and leaves its edits. One that finds a form
//! whose meaning it cannot keep returns what the form is, and the statement is
//! refused.

use std::ops::Range;

use super::arrays::{Param, arrays, listed_ids, to_any};
use super::names;
use super::pages::{array_of_ids, columns_beside_min, first_of_each_arm, joined_pages, tagged_ids};
use super::recursive::recursive_queries;
use super::statement::{Comparison, Operator, Source, Statement};
use super::token::Kind;
use super::update_or_ignore::update_or_ignore;

type Refusal = String;

/// Runs every rule, one that edits inside an operand before one that wraps it. With
/// `as_arrays` its lists are bound as arrays, and it returns what [`arrays`] does.
pub(super) fn apply(statement: &mut Statement<'_>, as_arrays: bool) -> Result<Vec<Param>, Refusal> {
    let comparisons = statement.comparisons()?;
    words(statement)?;
    let numbers = placeholders(statement)?;
    let params = if as_arrays {
        arrays(statement, &comparisons, &numbers)
    } else {
        Vec::new()
    };
    if params.is_empty() {
        for (at, number) in numbers {
            statement.replace(at, &format!("${number}"));
        }
    }
    // In either text: it binds nothing.
    listed_ids(statement);
    inserts(statement)?;
    symbols(statement)?;
    functions(statement)?;
    casts(statement)?;
    comparisons
        .iter()
        .try_for_each(|comparison| booleans_compared(statement, comparison))?;
    booleans_chosen(statement)?;
    conditions(statement, &comparisons);
    update_or_ignore(statement)?;
    for comparison in &comparisons {
        match comparison.operator {
            Operator::Is { not } => null_safe(statement, comparison, not),
            Operator::Like => like(statement, comparison),
            Operator::In => {
                empty_list(statement, comparison);
                array_of_ids(statement, comparison);
                tagged_ids(statement, comparison);
            }
            Operator::InTable => {
                statement.wrap(comparison.right.clone(), "(SELECT * FROM ", ")");
            }
            _ => {}
        }
    }
    row_numbers(statement)?;
    let mut folded = Vec::new();
    for comparison in &comparisons {
        no_case_compared(statement, comparison, &mut folded)?;
    }
    no_case_counted(statement, &mut folded);
    for comparison in &comparisons {
        json_ordered(statement, comparison)?;
    }
    sort_keys(statement, &mut folded)?;
    // Before the next two: what a rule adds at the end goes after what is there.
    planner_pins(statement)?;
    list_order(statement);
    conflicts_ignored(statement)?;
    if (0..statement.len()).any(|at| statement.word(at, "COLLATE") && !folded.contains(&at)) {
        return Err("COLLATE outside a comparison, a sort key or a COUNT(DISTINCT …)".to_owned());
    }
    no_limit(statement)?;
    // Last, because these copy, replace or add to what the other rules have written.
    recursive_queries(statement)?;
    columns_beside_min(statement)?;
    joined_pages(statement)?;
    first_of_each_arm(statement);
    Ok(params)
}

/// Function names, the words nothing here may hold, and the names PostgreSQL
/// would fold.
fn words(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        let name = statement.name(at).unwrap_or_default();
        // `INDEXED BY` names an index, not a table, and `planner_pins` drops it.
        let is_hint = statement.word(at.wrapping_sub(2), "INDEXED")
            && statement.word(at.wrapping_sub(1), "BY");
        if name.to_ascii_lowercase().starts_with("sqlite_") && !is_hint {
            return Err(format!("SQLite's own table {name}"));
        }
        if !statement.is(at, Kind::Word) || statement.is_keyword(at) {
            continue;
        }
        let word = statement.text(at);
        if statement.is_qualified(at) {
            if names::needs_quotes(word) {
                statement.replace(at, &format!("\"{word}\""));
            }
            continue;
        }
        // `NULLS FIRST`: words only there.
        if statement.word(at.wrapping_sub(1), "NULLS") {
            continue;
        }
        if names::is_refused(word) {
            return Err(format!("the keyword {}", word.to_uppercase()));
        }
        // `INTO x (a, b)`, `INTO x AS y (a, b)` and `WITH x(a, b) AS (…)`.
        let as_query = statement.after(at + 1);
        let into = |at: Option<usize>| at.is_some_and(|at| statement.word(at, "INTO"));
        let lists_columns = into(at.checked_sub(1))
            || (into(at.checked_sub(3)) && statement.word(at - 1, "AS"))
            || (statement.word(as_query, "AS")
                && (statement.symbol(as_query + 1, "(")
                    || statement.any_word(as_query + 1, &["NOT", "MATERIALIZED"])));
        if statement.symbol(at + 1, "(") && !lists_columns {
            let function = names::postgres_function(word)
                .ok_or_else(|| format!("the function {}", word.to_lowercase()))?;
            if !function.eq_ignore_ascii_case(word) {
                statement.replace(at, function);
            }
        } else if names::needs_quotes(word) {
            statement.replace(at, &format!("\"{word}\""));
        }
    }
    Ok(())
}

/// Where each placeholder is, with its number: that of `?5`, and for a bare `?` one above
/// the highest before it.
///
/// That is SQLite's number for it, but sqlx's SQLite driver binds by another: it
/// counts the parameters that have none of their own. The two agree while every
/// bare `?` comes below the numbered ones (`?, ?, ?3`). Where they do not
/// (`?5, ?2, ?`), SQLite runs with another value than `$6` would have, so the
/// statement is refused.
fn placeholders(statement: &Statement<'_>) -> Result<Vec<(usize, usize)>, Refusal> {
    let mut numbers = Vec::new();
    let (mut highest, mut bare) = (0_usize, 0);
    for at in 0..statement.len() {
        if !statement.is(at, Kind::Placeholder) {
            continue;
        }
        let digits = &statement.text(at)[1..];
        let number = if digits.is_empty() {
            bare += 1;
            if highest + 1 != bare {
                return Err(
                    "a bare ? after a numbered one, which SQLite and sqlx number apart".to_owned(),
                );
            }
            bare
        } else {
            let number = digits.parse().ok().filter(|&number| number > 0);
            number.ok_or_else(|| format!("the placeholder ?{digits}"))?
        };
        highest = highest.max(number);
        numbers.push((at, number));
    }
    Ok(numbers)
}

/// The operators that mean the same on both, and `||` only where it binds the
/// same: tighter than arithmetic in SQLite, looser in PostgreSQL.
fn symbols(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        if !statement.is(at, Kind::Symbol) {
            continue;
        }
        match statement.text(at) {
            "==" => statement.replace(at, "="),
            "||" => {
                let left = statement.operand_to(at);
                let whole = left.start..statement.operand_from(at + 1).end;
                let parts: Vec<usize> = statement.level(whole.clone()).collect();
                if parts
                    .iter()
                    .any(|&at| ["+", "-", "*"].contains(&statement.text(at)))
                {
                    return Err("|| beside arithmetic with no brackets around it".to_owned());
                }
                let mut from = whole.start;
                for end in parts
                    .into_iter()
                    .filter(|&at| statement.symbol(at, "||"))
                    .chain([whole.end])
                {
                    refuse_boolean(statement, from..end, "||")?;
                    refuse_fraction(statement, from..end, "||")?;
                    from = end + 1;
                }
            }
            // The schema has the operator for a text. On JSON it would be
            // PostgreSQL's own, which looks for a key named `$.a`.
            "->" => {
                let is_json = |at| {
                    let calls = ["json", "json_object", "json_array"];
                    calls.iter().any(|call| statement.is_call(at, call))
                };
                if statement.operand_to(at).any(is_json) {
                    return Err("-> on what json(…) makes".to_owned());
                }
            }
            "/" | "%" | "&" | "|" | "~" | "<<" | ">>" | "->>" => {
                return Err(format!("the operator {}", statement.text(at)));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Refuses a boolean where it becomes text: `1` in SQLite, `true` in
/// PostgreSQL.
fn refuse_boolean(
    statement: &Statement<'_>,
    range: Range<usize>,
    place: &str,
) -> Result<(), Refusal> {
    if is_boolean(statement, range) == Some(false) {
        Ok(())
    } else {
        Err(format!("a boolean, or what may be one, in {place}"))
    }
}

/// Refuses a fraction where it becomes text: `2.0` in SQLite, `2` in PostgreSQL.
fn refuse_fraction(
    statement: &Statement<'_>,
    mut range: Range<usize>,
    place: &str,
) -> Result<(), Refusal> {
    let is_fraction = |at| {
        let is_column = |name| names::FRACTIONS.contains(&name);
        statement.name(at).is_some_and(is_column) || statement.is_call(at, "julianday")
    };
    if range.any(is_fraction) {
        return Err(format!("a fraction in {place}"));
    }
    Ok(())
}

/// The functions whose arguments or result need more than another name.
fn functions(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        if !statement.is(at, Kind::Word)
            || statement.is_keyword(at)
            || !statement.symbol(at + 1, "(")
        {
            continue;
        }
        let name = statement.text(at).to_ascii_lowercase();
        let arguments = statement.arguments(at);
        let whole = at..statement.after(at + 1);
        match name.as_str() {
            // SQLite's fold ASCII letters only, as PostgreSQL's do under "C".
            "lower" | "upper" => {
                if let [text] = arguments.as_slice() {
                    statement.wrap(text.clone(), "", " COLLATE \"C\"");
                }
            }
            "max" | "min" if arguments.iter().any(|value| is_json_text(statement, value)) => {
                return Err(format!("{name} of a JSON value"));
            }
            "max" | "min" if arguments.len() > 1 => {
                let function = if name == "max" { "GREATEST" } else { "LEAST" };
                statement.null_if_any(at, function);
            }
            "group_concat" => match arguments.as_slice() {
                [text] => statement.wrap(text.clone(), "", ", ','"),
                [_, _] => {}
                _ => return Err("GROUP_CONCAT with these arguments".to_owned()),
            },
            "ferrofin_clean_value" => stored_clean_value(statement, whole, &arguments)?,
            // SQLite's registered clock function; PostgreSQL has `clock_timestamp()`,
            // the clock at statement execution (not `now()`, fixed for the transaction).
            "ferrofin_now_ms" => {
                if !arguments.is_empty() {
                    return Err("ferrofin_now_ms with arguments".to_owned());
                }
                statement.drop(whole.clone());
                statement.replace(
                    whole.start,
                    "(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint",
                );
            }
            "json_object" | "json_array" => {
                refuse_as_json(statement, arguments, &name)?;
                if !is_read_as_json(statement, at) {
                    // PostgreSQL writes spaces into it.
                    statement.wrap(whole, "CAST(ferrofin_json(", ") AS TEXT)");
                }
            }
            "json_set" => {
                refuse_as_json(statement, arguments.into_iter().skip(2).collect(), &name)?;
            }
            // Its helper takes text only.
            "json_group_array" => {
                if arguments
                    .iter()
                    .any(|argument| holds_json(statement, argument))
                {
                    return Err("JSON inside json_group_array".to_owned());
                }
                refuse_as_json(statement, arguments, &name)?;
            }
            "printf" => {
                for argument in arguments {
                    refuse_boolean(statement, argument, "printf")?;
                }
            }
            // From the end in SQLite when it is negative.
            "substr" => {
                let counted = arguments
                    .get(1)
                    .is_some_and(|start| counts_from_the_start(statement, start.clone()));
                if !counted {
                    return Err(
                        "substr from a place that is neither a number above 0 nor length(…) + 1"
                            .to_owned(),
                    );
                }
                // PostgreSQL's takes a 32-bit length only, and a bind has 64.
                if let Some(length) = arguments.get(2)
                    && !statement.is(length.start, Kind::Number)
                    && !statement.text(length.start).eq_ignore_ascii_case("length")
                {
                    statement.wrap(length.clone(), "CAST(", " AS INTEGER)");
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `ferrofin_clean_value` of a guide airing's title, or of the values of its genre
/// list: PostgreSQL stores what it makes of them in columns of their own
/// (`live_tv_clean`), which are read instead. Of anything else it is refused.
fn stored_clean_value(
    statement: &mut Statement<'_>,
    call: Range<usize>,
    arguments: &[Range<usize>],
) -> Result<(), Refusal> {
    let of_airing = |argument: &Range<usize>, name: &str| {
        let argument = statement.bare(argument.clone());
        let column = argument.end.checked_sub(1)?;
        let is_airings = statement.table_of(column) == Some("FerrofinLiveTvPrograms");
        (is_airings && is_column_of(statement, argument, &[name])).then_some(column)
    };
    let stored = match arguments {
        [text] => of_airing(text, "Title")
            .map(|title| (title, "\"CleanTitle\""))
            .or_else(|| {
                let genres = list_read_once(statement, text)?;
                Some((of_airing(&genres, "Genres")?, "\"CleanGenres\""))
            }),
        _ => None,
    };
    let (column, clean) = stored.ok_or("ferrofin_clean_value of what is not stored clean")?;
    statement.replace(column, clean);
    statement.drop(call.start..call.start + 2);
    statement.drop(call.end - 1..call.end);
    Ok(())
}

/// The list `value` is one of, when the query reads `json_each(list)` alone, and
/// neither `value` a second time nor `*`.
fn list_read_once(statement: &Statement<'_>, value: &Range<usize>) -> Option<Range<usize>> {
    let is_value = |at| {
        let name = statement.name(at);
        name.is_some_and(|name| name.eq_ignore_ascii_case("value"))
    };
    let sources = statement.sources_around(value.start);
    let [list] = sources.as_slice() else {
        return None;
    };
    let query = list
        .parent
        .map_or(0..statement.len(), |open| open..statement.after(open));
    let reads = query.filter(|&at| is_value(at) || statement.symbol(at, "*"));
    match statement.arguments(list.at).as_slice() {
        [of] if value.len() == 1
            && is_value(value.start)
            && statement.is_call(list.at, "json_each")
            && reads.count() == 1 =>
        {
            Some(of.clone())
        }
        _ => None,
    }
}

/// Whether something in `range` is JSON to SQLite.
fn holds_json(statement: &Statement<'_>, range: &Range<usize>) -> bool {
    range.clone().any(|at| {
        statement.text(at).to_ascii_lowercase().starts_with("json") || statement.symbol(at, "->")
    })
}

/// Refuses an argument that `function` puts into a document as another value
/// than SQLite does. SQLite puts JSON in as what it is; of PostgreSQL's helpers
/// only `json`, `json_object` and `json_array` return it as JSON, and the others
/// as text.
fn refuse_as_json(
    statement: &Statement<'_>,
    arguments: Vec<Range<usize>>,
    function: &str,
) -> Result<(), Refusal> {
    for argument in arguments {
        refuse_boolean(statement, argument.clone(), function)?;
        refuse_fraction(statement, argument.clone(), function)?;
        let name = statement.text(argument.start).to_ascii_lowercase();
        let is_json = ["json", "json_object", "json_array"].contains(&name.as_str())
            && statement.after(argument.start + 1) == argument.end;
        if !is_json && holds_json(statement, &argument) {
            return Err(format!(
                "JSON inside {function}, which would store a number as a string (json(…) keeps it)"
            ));
        }
    }
    Ok(())
}

/// Whether the JSON the call at `at` makes is the argument of a function that
/// takes JSON.
fn is_read_as_json(statement: &Statement<'_>, at: usize) -> bool {
    let mut around = at;
    while let Some(open) = statement.parent(around) {
        let name = open.checked_sub(1).map_or("", |name| statement.text(name));
        match name.to_ascii_lowercase().as_str() {
            "json" | "json_each" | "json_object" | "json_array" => return true,
            // `json_patch(text, json)`, `json_set(text, path, json)`
            "json_patch" | "json_set" => {
                return !statement.arguments(open - 1)[0].contains(&at);
            }
            "coalesce" => {}
            _ if statement.word(open, "CASE") => {}
            _ => return false,
        }
        around = if statement.word(open, "CASE") {
            open
        } else {
            open - 1
        };
    }
    false
}

/// Whether the second argument of a `substr` is surely above 0.
fn counts_from_the_start(statement: &Statement<'_>, start: Range<usize>) -> bool {
    if start.len() == 1 {
        return statement.is(start.start, Kind::Number)
            && !statement.text(start.start).starts_with('0');
    }
    let length = start.start;
    let end = statement.after(length + 1);
    statement.text(length).eq_ignore_ascii_case("length")
        && statement.symbol(end, "+")
        && statement.is(end + 1, Kind::Number)
        && end + 2 == start.end
        && statement.text(end + 1) != "0"
}

/// `CAST`: of a boolean to a number, or to text by way of the `0`/`1` it is in
/// SQLite; of a whole number, or a value out of a JSON document, to `BIGINT`; and
/// of anything but a fraction to `TEXT`.
///
/// The others are refused. SQLite reads the number at the start of a text, where
/// PostgreSQL fails, and cuts a fraction off, where PostgreSQL rounds it. Its
/// `INTEGER` holds 64 bits and PostgreSQL's 32, its `REAL` 64 and PostgreSQL's
/// 32.
fn casts(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        if !statement.word(at, "CAST") {
            continue;
        }
        let end = statement.after(at + 1);
        let to = statement
            .level(at + 2..end - 1)
            .find(|&at| statement.word(at, "AS"))
            .ok_or("CAST with no type")?;
        let kind = statement.text(to + 1).to_uppercase();
        let value = at + 2..to;
        let boolean = is_boolean(statement, value.clone());
        let renders = to + 3 == end
            && match kind.as_str() {
                "INTEGER" => boolean == Some(true),
                "BIGINT" => boolean == Some(true) || is_whole(statement, value.clone()),
                "TEXT" => refuse_fraction(statement, value.clone(), "text").is_ok(),
                _ => false,
            };
        if !renders {
            return Err(format!("CAST of this to {kind}"));
        }
        statement.replace(to + 1, &kind);
        match boolean {
            Some(true) if kind != "INTEGER" => statement.wrap(value, "CAST(", " AS INTEGER)"),
            Some(_) => {}
            None => return Err("CAST of what may be a boolean".to_owned()),
        }
    }
    Ok(())
}

/// Whether the expression is surely a whole number, or a value out of a JSON
/// document, which PostgreSQL has as text and SQLite as the number it is.
fn is_whole(statement: &Statement<'_>, range: Range<usize>) -> bool {
    let range = statement.bare(range);
    let first = range.start;
    if range.len() == 1 && statement.is(first, Kind::Number) {
        return statement.text(first).bytes().all(|b| b.is_ascii_digit());
    }
    if statement.symbol(first + 1, "(") && statement.after(first + 1) == range.end {
        let mut arguments = statement.arguments(first).into_iter();
        return match statement.text(first).to_ascii_lowercase().as_str() {
            "count" | "length" | "json_extract" => true,
            "sum" | "max" | "min" | "coalesce" => {
                arguments.all(|argument| is_whole(statement, argument))
            }
            _ => false,
        };
    }
    is_column_of(statement, range.clone(), names::WHOLE_NUMBERS) || is_json_value(statement, &range)
}

/// Whether the expression is the `value` of a `json_each`.
fn is_json_value(statement: &Statement<'_>, range: &Range<usize>) -> bool {
    let column = range.end.saturating_sub(1);
    if !statement.text(column).eq_ignore_ascii_case("value") {
        return false;
    }
    let is_json_each =
        |source: &Source<'_>| statement.text(source.at).eq_ignore_ascii_case("json_each");
    match range.len() {
        1 => statement.sources_around(column).iter().any(is_json_each),
        3 => statement
            .name(range.start)
            .and_then(|alias| statement.source(alias, column))
            .is_some_and(|source| is_json_each(&source)),
        _ => false,
    }
}

/// Whether a value out of a JSON document is in the expression as it is, with no
/// `CAST` around it. PostgreSQL has a text for it, SQLite the number it may be.
fn is_json_text(statement: &Statement<'_>, range: &Range<usize>) -> bool {
    let mut at = range.start;
    while at < range.end {
        if statement.word(at, "CAST") {
            at = statement.after(at + 1);
            continue;
        }
        if statement.is_call(at, "json_extract")
            || statement.symbol(at, "->")
            || is_json_value(statement, &(at..at + 1))
        {
            return true;
        }
        at += 1;
    }
    false
}

/// Refuses `<` and the like on a value out of a JSON document: as texts, `10`
/// comes before `9`.
fn json_ordered(statement: &Statement<'_>, comparison: &Comparison) -> Result<(), Refusal> {
    let orders = match comparison.operator {
        Operator::Between => true,
        Operator::Symbol => ["<", "<=", ">", ">="].contains(&statement.text(comparison.at)),
        _ => false,
    };
    let is_json = |range| is_json_text(statement, range);
    if orders && (is_json(&comparison.left) || is_json(&comparison.right)) {
        return Err(format!("{} on a JSON value", statement.text(comparison.at)));
    }
    Ok(())
}

/// Whether the expression is a column with one of `names`.
fn is_column_of(statement: &Statement<'_>, range: Range<usize>, names: &[&str]) -> bool {
    let range = statement.bare(range);
    let column = range.end.saturating_sub(1);
    (range.len() == 1 || (range.len() == 3 && statement.is_qualified(column)))
        && statement
            .name(column)
            .is_some_and(|name| names.contains(&name))
}

/// Whether PostgreSQL has a boolean for the expression, where SQLite has `0` or
/// `1`. `None` when a column's name does not say.
fn is_boolean(statement: &Statement<'_>, range: Range<usize>) -> Option<bool> {
    let range = statement.bare(range);
    let first = range.start;
    if range.is_empty() {
        return Some(false);
    }
    if statement.word(first, "SELECT") {
        return match statement.select_list(first).as_slice() {
            [only] => is_boolean(statement, only.clone()),
            _ => Some(false),
        };
    }
    let is_condition = |at| {
        statement.compares(at)
            || statement.any_word(at, &["AND", "OR", "IS", "LIKE", "IN", "BETWEEN"])
    };
    if statement.any_word(first, &["NOT", "EXISTS", "TRUE", "FALSE"])
        || statement.level(range.clone()).any(is_condition)
    {
        return Some(true);
    }
    if statement.word(first, "CASE") && statement.after(first) == range.end {
        return any_boolean(statement, branches(statement, first));
    }
    if statement.symbol(first + 1, "(") && statement.after(first + 1) == range.end {
        let mut arguments = statement.arguments(first);
        return match statement.text(first).to_ascii_lowercase().as_str() {
            "json_valid" => Some(true),
            "coalesce" | "max" | "min" => any_boolean(statement, arguments),
            "nullif" => {
                arguments.truncate(1);
                any_boolean(statement, arguments)
            }
            _ => Some(false),
        };
    }
    let column = range.end - 1;
    let is_column = range.len() == 1 || (range.len() == 3 && statement.is_qualified(column));
    match statement.name(column) {
        Some(name) if is_column => names::is_boolean_column(statement.table_of(column), name),
        _ => Some(false),
    }
}

fn any_boolean(statement: &Statement<'_>, ranges: Vec<Range<usize>>) -> Option<bool> {
    let mut known = Some(false);
    for range in ranges {
        match is_boolean(statement, range) {
            Some(true) => return Some(true),
            Some(false) => {}
            None => known = None,
        }
    }
    known
}

/// What follows each `THEN` and the `ELSE` of the `CASE` at `at`.
pub(super) fn branches(statement: &Statement<'_>, at: usize) -> Vec<Range<usize>> {
    let end = statement.after(at) - 1;
    let mut found = Vec::new();
    let mut start = None;
    for at in statement.level(at + 1..end) {
        if statement.any_word(at, &["WHEN", "ELSE"]) {
            found.extend(start.take().map(|start| start..at));
        }
        if statement.any_word(at, &["THEN", "ELSE"]) {
            start = Some(at + 1);
        }
    }
    found.extend(start.map(|start| start..end));
    found
}

/// Where a `0` or `1` is the expression's value.
fn digits(statement: &Statement<'_>, range: Range<usize>) -> Vec<usize> {
    let range = statement.bare(range);
    let first = range.start;
    let inner = if range.is_empty() {
        Vec::new()
    } else if range.len() == 1 {
        let digit =
            statement.is(first, Kind::Number) && ["0", "1"].contains(&statement.text(first));
        return if digit { vec![first] } else { Vec::new() };
    } else if statement.word(first, "SELECT") {
        let mut list = statement.select_list(first);
        if list.len() > 1 {
            list.clear();
        }
        list
    } else if statement.word(first, "CASE") && statement.after(first) == range.end {
        branches(statement, first)
    } else if statement.symbol(first + 1, "(")
        && statement.after(first + 1) == range.end
        && ["coalesce", "max", "min", "nullif"]
            .contains(&statement.text(first).to_ascii_lowercase().as_str())
    {
        statement.arguments(first)
    } else {
        Vec::new()
    };
    inner
        .into_iter()
        .flat_map(|range| digits(statement, range))
        .collect()
}

/// Writes the `0`/`1` that are the expression's value as `FALSE`/`TRUE`.
fn make_boolean(statement: &mut Statement<'_>, range: Range<usize>) {
    for at in digits(statement, range) {
        let value = if statement.text(at) == "0" {
            "FALSE"
        } else {
            "TRUE"
        };
        statement.replace(at, value);
    }
}

/// [`make_boolean`] on `range` when `beside`, which it is compared with, is a
/// boolean.
fn make_boolean_beside(
    statement: &mut Statement<'_>,
    beside: Range<usize>,
    range: Range<usize>,
) -> Result<(), Refusal> {
    match is_boolean(statement, beside) {
        Some(true) => make_boolean(statement, range),
        None if !digits(statement, range).is_empty() => {
            return Err("0 or 1 beside what may be a boolean".to_owned());
        }
        _ => {}
    }
    Ok(())
}

/// `0`/`1` compared with a boolean, or assigned to one.
fn booleans_compared(
    statement: &mut Statement<'_>,
    comparison: &Comparison,
) -> Result<(), Refusal> {
    let Comparison { left, right, .. } = comparison;
    match comparison.operator {
        Operator::In => {
            let list = right.start + 1..right.end - 1;
            if statement.word(list.start, "SELECT") {
                return Ok(());
            }
            for item in statement.split(list) {
                make_boolean_beside(statement, left.clone(), item)?;
            }
            Ok(())
        }
        Operator::Like | Operator::Between | Operator::InTable => Ok(()),
        Operator::Assign => {
            if is_boolean(statement, left.clone()) == Some(false) {
                return refuse_boolean(statement, right.clone(), "a column that is none");
            }
            make_boolean_beside(statement, left.clone(), right.clone())
        }
        Operator::Symbol | Operator::Is { .. } => {
            make_boolean_beside(statement, left.clone(), right.clone())?;
            make_boolean_beside(statement, right.clone(), left.clone())
        }
    }
}

/// `COALESCE` and `CASE` that choose between a boolean and a `0`/`1`.
fn booleans_chosen(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        let whole = if statement.word(at, "CASE") {
            at..statement.after(at)
        } else if statement.text(at).eq_ignore_ascii_case("coalesce")
            && statement.symbol(at + 1, "(")
        {
            at..statement.after(at + 1)
        } else {
            continue;
        };
        make_boolean_beside(statement, whole.clone(), whole)?;
    }
    Ok(())
}

/// A `0`/`1` that is a whole condition: `WHERE 1`, `AND 0`.
fn conditions(statement: &mut Statement<'_>, comparisons: &[Comparison]) {
    let bounds: Vec<usize> = comparisons
        .iter()
        .filter(|comparison| comparison.operator == Operator::Between)
        .map(|comparison| statement.operand_from(comparison.right.start).end)
        .collect();
    let compares = |statement: &Statement<'_>, at: usize| {
        statement.compares(at)
            || statement.any_word(at, &["IS", "IN", "LIKE", "BETWEEN", "NOT", "ESCAPE"])
    };
    for at in 0..statement.len() {
        let joins = statement.any_word(at, &["AND", "OR"]) && !bounds.contains(&at);
        let searched = statement.word(at, "WHEN")
            && statement
                .parent(at)
                .is_some_and(|case| statement.word(case + 1, "WHEN"));
        let starts = statement.any_word(at, &["WHERE", "HAVING", "ON"])
            || (statement.word(at, "NOT") && !statement.word(at.wrapping_sub(1), "IS"));
        if joins || searched || starts {
            let next = statement.operand_from(at + 1);
            if !compares(statement, next.end) {
                make_boolean(statement, next);
            }
        }
        if joins {
            let previous = statement.operand_to(at);
            let before = previous.start.checked_sub(1);
            let is_operand = before.is_some_and(|before| {
                compares(statement, before) || statement.any_word(before, &["AND", "OR"])
            });
            if !is_operand {
                make_boolean(statement, previous);
            }
        }
    }
}

/// `INSERT`: a `0`/`1` in a boolean column's place, and `OR IGNORE`.
fn inserts(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        if !statement.word(at, "INSERT") {
            continue;
        }
        let mut into = at + 1;
        if statement.word(into, "OR") {
            let action = statement.text(at + 2);
            if !action.eq_ignore_ascii_case("IGNORE") {
                return Err(format!("INSERT OR {}", action.to_uppercase()));
            }
            into = at + 3;
            statement.drop(at + 1..into);
        }
        let table = statement
            .name(into + 1)
            .filter(|_| statement.word(into, "INTO"))
            .ok_or("an INSERT into nothing")?;
        let open = if statement.word(into + 2, "AS") {
            into + 4
        } else {
            into + 2
        };
        if !statement.symbol(open, "(") {
            return Err("an INSERT with no list of columns".to_owned());
        }
        let target = statement.name(open - 1).unwrap_or(table);
        upserted_columns(statement, at, target);
        let booleans: Vec<bool> = statement
            .split(open + 1..statement.after(open) - 1)
            .into_iter()
            .map(|column| {
                statement
                    .name(column.start)
                    .is_some_and(|name| names::is_boolean_column(Some(table), name) == Some(true))
            })
            .collect();
        let rows = inserted_rows(statement, statement.after(open));
        for (value, &boolean) in rows
            .into_iter()
            .flat_map(|row| row.into_iter().zip(&booleans))
        {
            if boolean {
                make_boolean(statement, value);
            } else {
                refuse_boolean(statement, value, "a column that is none")?;
            }
        }
    }
    Ok(())
}

/// The values of each row an `INSERT` adds, whose `VALUES` or `SELECT` comes
/// after `from`.
fn inserted_rows(statement: &Statement<'_>, from: usize) -> Vec<Vec<Range<usize>>> {
    let level: Vec<usize> = statement.level(from..statement.len()).collect();
    if statement.word(from, "VALUES") {
        return level
            .into_iter()
            .skip(1)
            .take_while(|&at| statement.symbol(at, "(") || statement.symbol(at, ","))
            .filter(|&at| statement.symbol(at, "("))
            .map(|at| statement.split(at + 1..statement.after(at) - 1))
            .collect();
    }
    level
        .into_iter()
        .filter(|&at| statement.word(at, "SELECT"))
        .map(|at| statement.select_list(at))
        .collect()
}

/// `ON CONFLICT … DO UPDATE SET n = n + 1`: a column with no table before it is
/// the stored row's in SQLite, and ambiguous to PostgreSQL. One inside a
/// subquery is left alone: it may be the subquery's.
fn upserted_columns(statement: &mut Statement<'_>, insert: usize, target: &str) {
    let level: Vec<usize> = statement.level(insert..statement.len()).collect();
    let Some(set) = level.iter().copied().find(|&at| {
        statement.word(at, "SET")
            && statement.word(at - 1, "UPDATE")
            && statement.word(at - 2, "DO")
    }) else {
        return;
    };
    let end = level
        .into_iter()
        .find(|&at| at > set && (statement.word(at, "RETURNING") || statement.closes(at)))
        .unwrap_or(statement.len());
    let assigned: Vec<Range<usize>> = statement
        .assignments()
        .into_iter()
        .map(|equals| statement.operand_to(equals))
        .collect();
    for at in set + 1..end {
        let is_column = statement.name(at).is_some()
            && !statement.is_qualified(at)
            && !statement.symbol(at + 1, ".")
            && !statement.symbol(at + 1, "(")
            && !statement.any_word(at - 1, &["AS", "COLLATE"])
            && !assigned.iter().any(|left| left.contains(&at));
        let mut around = statement.parent(at);
        while around
            .is_some_and(|open| open > set && !statement.any_word(open + 1, &["SELECT", "WITH"]))
        {
            around = around.and_then(|open| statement.parent(open));
        }
        if is_column && around.is_none_or(|open| open < set) {
            statement.wrap(at..at + 1, &format!("\"{target}\"."), "");
        }
    }
}

/// Ends the `INSERT` at `at` with `ON CONFLICT DO NOTHING`, before what it
/// returns.
fn conflicts_ignored(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    let Some(at) = (0..statement.len())
        .find(|&at| statement.word(at, "INSERT") && statement.word(at + 1, "OR"))
    else {
        return Ok(());
    };
    let mut end = statement.len();
    for at in statement.level(at..end) {
        if statement.word(at, "CONFLICT") {
            return Err("INSERT OR IGNORE with an ON CONFLICT".to_owned());
        }
        if statement.word(at, "RETURNING") {
            end = at;
            break;
        }
    }
    statement.wrap(at..end, "", " ON CONFLICT DO NOTHING");
    Ok(())
}

/// `a IS b` is `a IS NOT DISTINCT FROM b`, unless `b` is `NULL` or a truth
/// value, which PostgreSQL's `IS` takes too.
///
/// PostgreSQL 17 reads no index for it, so an `IS` that SQLite looks a row up by
/// has to be written another way in the source.
fn null_safe(statement: &mut Statement<'_>, comparison: &Comparison, not: bool) {
    let value = comparison.right.clone();
    if statement.word(value.end, "DISTINCT") {
        return;
    }
    let truth = value.len() == 1
        && (statement.any_word(value.start, &["NULL", "TRUE", "FALSE"])
            || statement.is_replaced_by(value.start, &["TRUE", "FALSE"]));
    if truth {
        return;
    }
    if not {
        statement.replace(comparison.at + 1, "DISTINCT FROM");
    } else {
        statement.replace(comparison.at, "IS NOT DISTINCT FROM");
    }
}

/// `a IN ()` is false in SQLite, and `a NOT IN ()` true, for a NULL too. That is
/// what PostgreSQL makes of an array that holds nothing.
fn empty_list(statement: &mut Statement<'_>, comparison: &Comparison) {
    if comparison.right.len() > 2 {
        return;
    }
    to_any(statement, comparison);
    statement.replace(comparison.right.start, "('{}'");
}

/// `LIKE` ignores the case of ASCII letters in SQLite and knows no escape:
/// `ILIKE` under `"C"`, which folds no others, and with none.
fn like(statement: &mut Statement<'_>, comparison: &Comparison) {
    let at = comparison.at;
    if comparison.left.end < at {
        statement.replace(at - 1, "COLLATE \"C\" NOT");
        statement.replace(at, "ILIKE");
    } else {
        statement.replace(at, "COLLATE \"C\" ILIKE");
    }
    if !statement.word(comparison.right.end, "ESCAPE") {
        statement.wrap(comparison.right.clone(), "", " ESCAPE ''");
    }
}

/// `rowid`, of the tables that number their rows.
fn row_numbers(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        if !is_rowid(statement, at) {
            continue;
        }
        let tables: Vec<Option<&str>> = if statement.is_qualified(at) {
            vec![statement.table_of(at)]
        } else {
            let sources = statement.sources_around(at);
            sources.iter().map(|source| source.table).collect()
        };
        if tables.is_empty()
            || !tables
                .iter()
                .all(|table| table.is_some_and(names::is_sequenced))
        {
            return Err("the rowid of a table that has no \"FerrofinSeq\"".to_owned());
        }
        statement.replace(at, "\"FerrofinSeq\"");
    }
    Ok(())
}

pub(super) fn is_rowid(statement: &Statement<'_>, at: usize) -> bool {
    statement.is(at, Kind::Word) && statement.text(at).eq_ignore_ascii_case("rowid")
}

/// Compares `range` without regard to the case of ASCII letters, as SQLite's
/// `NOCASE` does.
fn fold(statement: &mut Statement<'_>, range: Range<usize>) {
    statement.wrap(range, "lower(", " COLLATE \"C\")");
}

/// `range` without the `COLLATE NOCASE` at its end, which it drops.
fn without_no_case(
    statement: &mut Statement<'_>,
    range: Range<usize>,
    folded: &mut Vec<usize>,
) -> Option<Range<usize>> {
    let collate = range.end.checked_sub(2).filter(|&at| {
        at > range.start
            && statement.word(at, "COLLATE")
            && statement.text(at + 1).eq_ignore_ascii_case("NOCASE")
    })?;
    statement.drop(collate..range.end);
    folded.push(collate);
    Some(range.start..collate)
}

/// `x COLLATE NOCASE = y` compares both sides without regard to case, whichever
/// side names it, so both are folded.
fn no_case_compared(
    statement: &mut Statement<'_>,
    comparison: &Comparison,
    folded: &mut Vec<usize>,
) -> Result<(), Refusal> {
    let left = without_no_case(statement, comparison.left.clone(), folded);
    if comparison.operator == Operator::In {
        // Only the left side's collation counts.
        let Some(left) = left else { return Ok(()) };
        fold(statement, left);
        let list = comparison.right.start + 1..comparison.right.end - 1;
        let items = if statement.word(list.start, "SELECT") {
            statement
                .level(list)
                .filter(|&at| statement.word(at, "SELECT"))
                .flat_map(|at| statement.select_list(at))
                .collect()
        } else {
            statement.split(list)
        };
        for item in items {
            fold(statement, item);
        }
        return Ok(());
    }
    let right = without_no_case(statement, comparison.right.clone(), folded);
    if left.is_none() && right.is_none() {
        return Ok(());
    }
    if comparison.operator != Operator::Symbol {
        return Err("COLLATE NOCASE with IS, LIKE, BETWEEN, SET or IN a table".to_owned());
    }
    fold(statement, left.unwrap_or_else(|| comparison.left.clone()));
    fold(statement, right.unwrap_or_else(|| comparison.right.clone()));
    Ok(())
}

/// `COUNT(DISTINCT x COLLATE NOCASE)`.
fn no_case_counted(statement: &mut Statement<'_>, folded: &mut Vec<usize>) {
    for at in 0..statement.len() {
        if statement.text(at).eq_ignore_ascii_case("count")
            && statement.symbol(at + 1, "(")
            && statement.word(at + 2, "DISTINCT")
        {
            let value = at + 3..statement.after(at + 1) - 1;
            if let Some(value) = without_no_case(statement, value, folded) {
                fold(statement, value);
            }
        }
    }
}

/// `ORDER BY`: a NULL is the lowest value in SQLite and the highest in
/// PostgreSQL. An item query that can tie ends with the order its rows were
/// inserted in, which SQLite's `rowid` gives. A query of the activity log ends with
/// the log's `"Id"` ([`log_tie_break`]).
fn sort_keys(statement: &mut Statement<'_>, folded: &mut Vec<usize>) -> Result<(), Refusal> {
    const AFTER: [&str; 5] = ["LIMIT", "OFFSET", "UNION", "ON", "RETURNING"];
    for order in 0..statement.len() {
        if !statement.word(order, "ORDER") {
            continue;
        }
        let end = statement
            .level(order + 2..statement.len())
            .find(|&at| statement.closes(at) || statement.any_word(at, &AFTER))
            .unwrap_or(statement.len());
        let keys = statement.split(order + 2..end);
        let tie =
            tie_break(statement, order, &keys).or_else(|| log_tie_break(statement, order, &keys));
        for key in &keys {
            let find = |word| {
                statement
                    .level(key.clone())
                    .find(|&at| statement.word(at, word))
            };
            let (descending, nulls) = (find("DESC"), find("NULLS"));
            let value = key.start
                ..descending
                    .or_else(|| find("ASC"))
                    .or(nulls)
                    .unwrap_or(key.end);
            if is_json_text(statement, &value) {
                return Err("a JSON value as a sort key".to_owned());
            }
            let pinned = statement.symbol(value.start, "+");
            if let Some(value) = without_no_case(statement, value.clone(), folded) {
                refuse_alias(statement, order, value.clone())?;
                fold(statement, value);
            } else if pinned {
                refuse_alias(statement, order, value)?;
            }
            if nulls.is_none() {
                let place = if descending.is_some() {
                    " NULLS LAST"
                } else {
                    " NULLS FIRST"
                };
                statement.wrap(key.clone(), "", place);
            }
        }
        if let (Some(tie), Some(last)) = (tie, keys.last()) {
            statement.wrap(last.clone(), "", &tie);
        }
    }
    Ok(())
}

/// `INSERT … SELECT … FROM (VALUES …) AS v` with no order: SQLite adds the rows as
/// the list has them, PostgreSQL as its plan finds them. So each row of the list
/// gets its number as a last value, and the `SELECT` is ordered by that. One that
/// reads more than the list has no order of the list's to keep.
fn list_order(statement: &mut Statement<'_>) {
    // With one of these SQLite's rows are not in the list's order either.
    const OTHER_ORDER: [&str; 3] = ["ORDER", "GROUP", "UNION"];
    let level: Vec<usize> = statement.level(0..statement.len()).collect();
    let find = |words: &[&str]| {
        let mut level = level.iter().copied();
        level.find(|&at| statement.any_word(at, words))
    };
    let (Some(_), Some(select), None) = (find(&["INSERT"]), find(&["SELECT"]), find(&OTHER_ORDER))
    else {
        return;
    };
    let mut sources = statement.sources_around(select);
    sources.retain(|source| source.at > select);
    let [list] = sources.as_slice() else {
        return;
    };
    let Some(alias) = list.alias.filter(|_| statement.word(list.at + 1, "VALUES")) else {
        return;
    };
    let end = find(&["LIMIT", "OFFSET", "ON", "RETURNING"]).unwrap_or(statement.len());
    let rows = statement.split(list.at + 2..statement.after(list.at) - 1);
    let [first, _, ..] = rows.as_slice() else {
        return;
    };
    let column = statement.split(first.start + 1..first.end - 1).len() + 1;
    for (number, row) in rows.into_iter().enumerate() {
        statement.wrap(row.end - 2..row.end - 1, "", &format!(", {number}"));
    }
    let order = format!(" ORDER BY \"{alias}\".column{column}");
    statement.wrap(select..end, "", &order);
}

/// Refuses the sort key `+name` or `name COLLATE NOCASE` when the select list has
/// something else as `name`. Of the two that name then has, a column's and the
/// result's, the text without the `+`, or with the function around it, would mean
/// the other one.
fn refuse_alias(statement: &Statement<'_>, order: usize, key: Range<usize>) -> Result<(), Refusal> {
    let key = statement.bare(key);
    let Some(name) = statement.name(key.start).filter(|_| key.len() == 1) else {
        return Ok(());
    };
    let start = statement.parent(order).map_or(0, |open| open + 1);
    let renamed = statement.level(start..order).any(|at| {
        statement.word(at, "AS")
            && statement.name(at + 1) == Some(name)
            && statement.name(at - 1) != Some(name)
    });
    if renamed {
        return Err(format!("the sort key {name}, a name the select list gives"));
    }
    Ok(())
}

/// The last sort key an item query needs: rows that tie on every key come back
/// in any order from PostgreSQL, another one for the next page.
fn tie_break(statement: &Statement<'_>, order: usize, keys: &[Range<usize>]) -> Option<String> {
    let scope = statement.parent(order);
    let start = scope.map_or(0, |open| open + 1);
    let before: Vec<usize> = statement.level(start..order).collect();
    let select = *before.iter().rfind(|&&at| statement.word(at, "SELECT"))?;
    // One row per group, or rows that are no item's.
    if before
        .iter()
        .any(|&at| statement.any_word(at, &["UNION", "GROUP"]))
        || statement.word(select + 1, "DISTINCT")
        || !aggregates(statement, select, scope).is_empty()
    {
        return None;
    }
    let source = statement
        .sources_around(order)
        .into_iter()
        .find(|source| source.parent == scope && carries_items(statement, *source, 0))?;
    let alias = source.alias?;
    let unique = keys.iter().any(|key| {
        let key = statement.bare(key.clone());
        let last = key.start + usize::from(statement.symbol(key.start + 1, ".")) * 2;
        let of_source = last == key.start
            || statement
                .name(key.start)
                .is_some_and(|name| name.eq_ignore_ascii_case(alias));
        let plain = last + 1 == key.end || statement.any_word(last + 1, &["ASC", "DESC"]);
        plain && of_source && (statement.name(last) == Some("Id") || is_rowid(statement, last))
    });
    (!unique).then(|| format!(", \"{alias}\".\"FerrofinSeq\""))
}

/// The last sort key of a query that reads entries of the activity log, as its pages
/// do: the log's own `"Id"`. SQLite gives entries that tie in the table's order, or
/// backwards when it walks the index of the dates backwards, as it does for a first
/// key of the date, descending; only a filter or a short page beside a second key
/// can make it sort there instead.
///
/// `None` for a query that sorts by that `"Id"` already, and for one whose rows are
/// no entries: another table's, `DISTINCT`, a group, a `UNION`, an aggregate.
fn log_tie_break(statement: &Statement<'_>, order: usize, keys: &[Range<usize>]) -> Option<String> {
    const LOG: &str = "ActivityLogs";
    let scope = statement.parent(order);
    let query = scope.map_or(0, |open| open + 1)..order;
    let find = |words: &[&str]| {
        let mut level = statement.level(query.clone());
        level.find(|&at| statement.any_word(at, words))
    };
    let select = find(&["SELECT"])?;
    let sources = statement.sources_around(order);
    let log = sources
        .iter()
        .find(|source| source.parent == scope && source.at > select)
        .filter(|first| first.table == Some(LOG))?;
    if find(&["DISTINCT", "GROUP", "UNION"]).is_some()
        || !aggregates(statement, select, scope).is_empty()
    {
        return None;
    }
    let sorts_by = |key: &Range<usize>, name| {
        let mut level = statement.level(key.clone());
        let end = level.find(|&at| statement.any_word(at, &["ASC", "DESC", "NULLS"]));
        let mut value = statement.bare(key.start..end.unwrap_or(key.end));
        is_column_of(statement, value.clone(), &[name])
            && value.next_back().and_then(|at| statement.table_of(at)) == Some(LOG)
    };
    if keys.iter().any(|key| sorts_by(key, "Id")) {
        return None;
    }
    let first = keys.first()?.clone();
    let descends = statement
        .level(first.clone())
        .any(|at| statement.word(at, "DESC"));
    let backwards = descends && sorts_by(&first, "DateCreated");
    let direction = if backwards { " DESC" } else { "" };
    Some(format!(", \"{}\".\"Id\"{direction}", log.alias?))
}

/// Where the select list of the query calls a function that makes one row of many.
pub(super) fn aggregates(
    statement: &Statement<'_>,
    select: usize,
    scope: Option<usize>,
) -> Vec<usize> {
    const AGGREGATES: [&str; 6] = [
        "count",
        "sum",
        "max",
        "min",
        "group_concat",
        "json_group_array",
    ];
    let is_aggregate = |&at: &usize| {
        let mut around = statement.parent(at);
        while around != scope {
            let Some(open) = around else { break };
            if statement.any_word(open + 1, &["SELECT", "WITH"]) {
                return false;
            }
            around = statement.parent(open);
        }
        statement.symbol(at + 1, "(")
            && AGGREGATES
                .iter()
                .any(|name| statement.text(at).eq_ignore_ascii_case(name))
            && statement.arguments(at).len() < 2
            && !statement.word(statement.after(at + 1), "OVER")
    };
    let items = statement.select_list(select).into_iter();
    items.flatten().filter(is_aggregate).collect()
}

/// Whether the source's rows are items, with every column of `BaseItems`.
fn carries_items(statement: &Statement<'_>, source: Source<'_>, depth: usize) -> bool {
    if source.table == Some("BaseItems") {
        return true;
    }
    let query = match source.table {
        None => statement.symbol(source.at, "(").then_some(source.at),
        Some(name) => (0..source.at).find_map(|at| {
            let defines = statement.name(at) == Some(name) && statement.word(at + 1, "AS");
            defines
                .then(|| (at + 2..at + 5).find(|&at| statement.symbol(at, "(")))
                .flatten()
        }),
    };
    let Some(open) = query.filter(|_| depth < 4) else {
        return false;
    };
    let Some(select) = statement
        .level(open + 1..statement.after(open) - 1)
        .find(|&at| statement.word(at, "SELECT"))
    else {
        return false;
    };
    statement.select_list(select).into_iter().any(|item| {
        item.len() == 3
            && statement.symbol(item.end - 1, "*")
            && statement
                .name(item.start)
                .and_then(|alias| {
                    statement
                        .sources_around(item.start)
                        .into_iter()
                        .find(|source| source.alias == Some(alias))
                })
                .is_some_and(|source| carries_items(statement, source, depth + 1))
    })
}

/// What steers SQLite's planner: a unary `+`, `INDEXED BY`, `NOT INDEXED`, and the
/// `CROSS` of a join that has an `ON`, which PostgreSQL takes none with. All of it goes,
/// but for what is below.
///
/// The `+` of `+a LIKE ?` becomes `(a || '')`, which no index of `a` serves; what `||`
/// refuses is refused here too. Without it PostgreSQL could take a trigram index of `a`
/// for any pattern, and for one without three letters or digits in a row it then reads
/// the whole index and the table. `NOT LIKE` needs no pin, as no index serves it.
///
/// Three kinds of `CROSS JOIN` keep their order ([`joined_row_by_row`]):
/// - One to `"UserData"`: for each item, such a statement reads the user's rows of that
///   item's few versions. PostgreSQL joins by its statistics, and has none of a table that
///   has just been filled. It then reads all of the user's rows for each item.
/// - One in a subquery that runs for each row around it ([`refers_outward`]): it starts
///   from that row's few rows, where PostgreSQL starts from every value of a type or every
///   item.
/// - One to a table `INDEXED BY` an index: for each row before it, the index finds the few
///   rows that go with it. For a user who has played much, PostgreSQL reads and hashes
///   every item of the libraries instead.
fn planner_pins(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        if statement.symbol(at, "+") && is_unary(statement, at) {
            statement.drop(at..at + 1);
            let operand = statement.operand_from(at + 1);
            if statement.word(operand.end, "LIKE") {
                refuse_boolean(statement, operand.clone(), "+ before LIKE")?;
                refuse_fraction(statement, operand.clone(), "+ before LIKE")?;
                statement.wrap(operand, "(", " || '')");
            }
        } else if statement.word(at, "INDEXED") {
            if statement.word(at + 1, "BY") {
                statement.drop(at..at + 3);
            } else {
                statement.drop(at - 1..at + 1);
            }
        } else if statement.word(at, "CROSS")
            && let Some(on) = join_condition(statement, at + 1)
        {
            let looked_up = (statement.name(at + 2) == Some("UserData")
                || refers_outward(statement, on.end)
                || is_indexed_by(statement, on.start))
                && joined_row_by_row(statement, at + 1, on);
            if !looked_up {
                statement.drop(at..at + 1);
            }
        }
    }
    Ok(())
}

/// Whether `INDEXED BY …` stands before the `ON` at `on`.
fn is_indexed_by(statement: &Statement<'_>, on: usize) -> bool {
    on > 3 && statement.word(on - 3, "INDEXED") && statement.word(on - 2, "BY")
}

/// Whether a query names a source of a query around it, from its `WHERE` on, where `from`
/// is the end of the condition of one of its joins. A name inside a bracket or past a
/// `UNION` does not count.
fn refers_outward(statement: &Statement<'_>, from: usize) -> bool {
    statement
        .level(from..statement.len())
        .take_while(|&at| !statement.closes(at) && !statement.word(at, "UNION"))
        .skip_while(|&at| !statement.word(at, "WHERE"))
        .filter(|&at| statement.is_qualified(at))
        .filter_map(|at| Some((at, statement.name(at.checked_sub(2)?)?)))
        .any(|(at, alias)| {
            let mut own = statement.sources_around(at).into_iter();
            statement.source(alias, at).is_some() && !own.any(|source| source.alias == Some(alias))
        })
}

/// Rewrites `t [AS] x [INDEXED BY i] ON c` after the `JOIN` at `join` as `LATERAL (SELECT * FROM t x
/// WHERE c OFFSET 0) AS x`. PostgreSQL then reads `t` once for each row before it,
/// whatever its planner expects. `on` is what [`join_condition`] found.
///
/// `OFFSET 0` stops PostgreSQL from folding the subquery into the query around it. It
/// also keeps the `WHERE` after the join out of it, so what limits the rows belongs in
/// `c`. Returns `false`, with nothing changed, when `t` has no alias.
pub(super) fn joined_row_by_row(
    statement: &mut Statement<'_>,
    join: usize,
    on: Range<usize>,
) -> bool {
    let hint = if is_indexed_by(statement, on.start) {
        3
    } else {
        0
    };
    let (table, alias) = (join + 1, on.start - 1 - hint);
    let has_as = alias == table + 2 && statement.word(table + 1, "AS");
    if alias != table + 1 && !has_as {
        return false;
    }
    let after = format!(" OFFSET 0) AS {}", statement.written(alias..alias + 1));
    statement.wrap(table..on.end, "LATERAL (SELECT * FROM ", &after);
    statement.replace(on.start, "WHERE");
    true
}

/// Whether the sign at `at` has nothing on its left.
fn is_unary(statement: &Statement<'_>, at: usize) -> bool {
    let Some(previous) = at.checked_sub(1) else {
        return true;
    };
    if statement.closes(previous) {
        return false;
    }
    match statement.token(previous).map(|token| token.kind) {
        Some(Kind::Symbol) => true,
        Some(Kind::Word) => {
            statement.is_keyword(previous)
                && !statement.any_word(previous, &["NULL", "TRUE", "FALSE"])
        }
        _ => false,
    }
}

/// The `ON` and the condition of the `JOIN` at `join`, if it has them.
pub(super) fn join_condition(statement: &Statement<'_>, join: usize) -> Option<Range<usize>> {
    const AFTER: [&str; 11] = [
        "JOIN",
        "CROSS",
        "LEFT",
        "INNER",
        "WHERE",
        "GROUP",
        "HAVING",
        "ORDER",
        "LIMIT",
        "UNION",
        "RETURNING",
    ];
    let ends = |&at: &usize| {
        statement.closes(at)
            || statement.symbol(at, ",")
            || statement.any_word(at, &AFTER)
            || (statement.word(at, "ON") && statement.word(at + 1, "CONFLICT"))
    };
    let mut inside = statement.level(join + 1..statement.len());
    let end = inside.find(ends).unwrap_or(statement.len());
    let on = statement
        .level(join + 1..end)
        .find(|&at| statement.word(at, "ON"))?;
    Some(on..end)
}

/// A negative `LIMIT` is no limit in SQLite and an error in PostgreSQL.
fn no_limit(statement: &mut Statement<'_>) -> Result<(), Refusal> {
    for at in 0..statement.len() {
        if statement.word(at, "LIMIT") && statement.symbol(at + 1, "-") {
            if !statement.is(at + 2, Kind::Number) {
                return Err("LIMIT of a negated expression".to_owned());
            }
            statement.drop(at..at + 3);
        }
    }
    Ok(())
}
