//! Lists as arrays. SQLite's text binds a list as one value for each place
//! (`IN (?, ?)`) or as one JSON text (`json_each(?)`); PostgreSQL's binds one array for
//! either.
//!
//! An `IN` list has a text, and so a plan, for each length, and an array one for all. And
//! PostgreSQL expects 200 rows of every `ferrofin_json_each`, whatever the list holds, and
//! of two joined the product: it builds hash tables for thousands of rows to read ten. Of
//! an array it expects as many as there are, or ten in a plan for any.
//!
//! A form these rules do not know stays the `IN` list or the JSON text it is, which finds
//! the same rows. Whether a list has an array is known only once it is bound: one that has
//! none (`with_arrays` in `sql/postgres.rs`) runs with the text without arrays.

use std::collections::HashMap;
use std::ops::Range;

use super::statement::{Comparison, Operator, Statement};
use super::token::Kind;

/// What a parameter of PostgreSQL's text is made of. The numbers are those of the
/// statement's binds, from 0.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Param {
    /// The bind as it is.
    Value(usize),
    /// An array of these binds.
    Values(Range<usize>),
    /// An array of the texts in the JSON list that this bind is.
    Json(usize),
}

/// Rewrites each list to read one array, writes the parameters' new numbers and returns
/// what each parameter is made of. Without a list it changes nothing and returns nothing:
/// every parameter is the bind of its number. `numbers` has the place of every
/// placeholder, with its number in SQLite.
pub(super) fn arrays(
    statement: &mut Statement<'_>,
    comparisons: &[Comparison],
    numbers: &[(usize, usize)],
) -> Vec<Param> {
    // The parameter of each list, by where its first placeholder is.
    let mut lists = HashMap::new();
    let is_in = |comparison: &&Comparison| comparison.operator == Operator::In;
    for comparison in comparisons.iter().filter(is_in) {
        let list = comparison.right.clone();
        if let Some(binds) = bound_list(statement, numbers, list.clone())
            && !names_collation(statement, comparison)
        {
            to_any(statement, comparison);
            statement.drop(list.start + 2..list.end - 1);
            lists.insert(list.start + 1, Param::Values(binds));
        }
    }
    for call in 0..statement.len() {
        let argument = call + 2;
        if statement.is_call(call, "json_each")
            && statement.is(argument, Kind::Placeholder)
            && statement.after(call + 1) == argument + 2
            && reads_value_alone(statement, call)
            && let Ok(at) = numbers.binary_search_by_key(&argument, |(at, _)| *at)
        {
            read_array(statement, comparisons, call);
            lists.insert(argument, Param::Json(numbers[at].1 - 1));
        }
    }
    if lists.is_empty() {
        return Vec::new();
    }
    let mut params = Vec::new();
    let mut places = HashMap::new();
    for (at, number) in numbers {
        if statement.is_replaced_by(*at, &[""]) {
            continue;
        }
        let param = lists.remove(at).unwrap_or(Param::Value(number - 1));
        let of_type = match param {
            Param::Json(_) => "::text[]",
            _ => "",
        };
        let place = places.entry(param).or_insert_with_key(|param| {
            params.push(param.clone());
            params.len()
        });
        statement.replace(*at, &format!("${place}{of_type}"));
    }
    params
}

/// The binds of a list that has a placeholder in each of its places, two or more with
/// numbers that follow one another. One value alone is best left a value: PostgreSQL
/// plans `a IN ($1)` as `a = $1`.
fn bound_list(
    statement: &Statement<'_>,
    numbers: &[(usize, usize)],
    list: Range<usize>,
) -> Option<Range<usize>> {
    let start = list.start + 1;
    let count = (list.len() - 1) / 2;
    let first = numbers.binary_search_by_key(&start, |(at, _)| *at).ok()?;
    let bound = numbers.get(first..first + count)?;
    let number = bound.first()?.1;
    let is_list = count > 1
        && list.len() % 2 == 1
        && bound.iter().enumerate().all(|(n, &placeholder)| {
            placeholder == (start + 2 * n, number + n)
                && (n == 0 || statement.symbol(start + 2 * n - 1, ","))
        });
    is_list.then(|| number - 1..number - 1 + count)
}

/// Whether the comparison names a collation, which another rule writes around each value.
fn names_collation(statement: &Statement<'_>, comparison: &Comparison) -> bool {
    (comparison.left.start..comparison.right.end).any(|at| statement.word(at, "COLLATE"))
}

/// `a IN` becomes `a = ANY`, and `a NOT IN` `a <> ALL`, for a right side that is an array.
pub(super) fn to_any(statement: &mut Statement<'_>, comparison: &Comparison) {
    if comparison.left.end < comparison.at {
        statement.replace(comparison.at - 1, "<>");
        statement.replace(comparison.at, "ALL");
    } else {
        statement.replace(comparison.at, "= ANY");
    }
}

/// Has the `json_each(?)` at `call` read an array: the array itself where the call is all
/// of an `IN (SELECT value FROM json_each(?))`, else `unnest` of it.
fn read_array(statement: &mut Statement<'_>, comparisons: &[Comparison], call: usize) {
    let end = statement.after(call + 1);
    let is_list = |comparison: &&Comparison| {
        comparison.operator == Operator::In
            && comparison.right == (call.saturating_sub(4)..end + 1)
            && statement.word(call - 3, "SELECT")
            && statement.name(call - 2) == Some("value")
            && !names_collation(statement, comparison)
    };
    if let Some(comparison) = comparisons.iter().find(is_list) {
        to_any(statement, comparison);
        statement.drop(call - 3..call + 2);
        statement.drop(end - 1..end);
    } else {
        // The rows of `ferrofin_json_each` compare by the bytes too.
        statement.wrap(call + 2..call + 3, "", " COLLATE \"C\"");
        unnested(statement, call);
    }
}

/// `json_each(json_array(a."Id", b."Id"))`, a list made of columns that hold ids:
/// `unnest(ARRAY[a."Id", b."Id"]::text[] …)`. PostgreSQL expects as many rows as it names,
/// and with 200 it reads the whole table that is joined to them. An id that is a number is
/// a text in it, as in `ferrofin_json_each`; a column of another name may hold what the two
/// write differently.
pub(super) fn listed_ids(statement: &mut Statement<'_>) {
    for call in 0..statement.len() {
        let array = call + 2;
        let end = statement.after(array + 1);
        let is_id = |column: Range<usize>| {
            let name = column.end - 1;
            let is_column =
                column.len() == 1 || (column.len() == 3 && statement.is_qualified(name));
            is_column
                && statement
                    .name(name)
                    .is_some_and(|name| name.ends_with("Id"))
        };
        if statement.is_call(call, "json_each")
            && statement.is_call(array, "json_array")
            && end + 1 == statement.after(call + 1)
            && statement.arguments(array).into_iter().all(is_id)
            && reads_value_alone(statement, call)
        {
            statement.replace(array, "ARRAY");
            statement.replace(array + 1, "[");
            statement.replace(end - 1, "]::text[] COLLATE \"C\"");
            unnested(statement, call);
        }
    }
}

/// Writes `unnest` for the `json_each` at `call`, and names its column `value`.
fn unnested(statement: &mut Statement<'_>, call: usize) {
    statement.replace(call, "unnest");
    if let Some(alias) = alias(statement, call) {
        statement.wrap(alias..alias + 1, "", "(value)");
    } else {
        let end = statement.after(call + 1);
        statement.wrap(end - 1..end, "", " AS json_each(value)");
    }
}

/// Where the alias of the function called at `call` is.
fn alias(statement: &Statement<'_>, call: usize) -> Option<usize> {
    let end = statement.after(call + 1);
    let alias = end + usize::from(statement.word(end, "AS"));
    statement.name(alias).map(|_| alias)
}

/// Whether the query that reads the `json_each` at `call` needs nothing of it but the
/// texts in it: not `key`, the only other column PostgreSQL's has, nor every column by a
/// `*`, nor `json_extract`, for which its values are lists or objects.
fn reads_value_alone(statement: &Statement<'_>, call: usize) -> bool {
    let name = alias(statement, call).map_or("json_each", |at| statement.name(at).unwrap_or(""));
    let query = statement
        .parent(call)
        .map_or(0..statement.len(), |open| open..statement.after(open));
    !query.into_iter().any(|at| {
        let table = statement.name(at.wrapping_sub(2)).unwrap_or("");
        let of_another = statement.is_qualified(at) && !table.eq_ignore_ascii_case(name);
        let is_star = statement.symbol(at, "*") && !statement.symbol(at.wrapping_sub(1), "(");
        let is_key = (statement.name(at)).is_some_and(|name| name.eq_ignore_ascii_case("key"));
        !of_another && (is_star || is_key || statement.is_call(at, "json_extract"))
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::{render, render_as};
    use super::Param::{self, Json, Value, Values};

    #[rstest]
    #[case(
        "SELECT a FROM t WHERE a IN (?, ?, ?)",
        "SELECT a FROM t WHERE a = ANY ($1)",
        &[Values(0..3)]
    )]
    #[case(
        "SELECT a FROM t WHERE b = ? AND a NOT IN (?,?) AND c = ?",
        "SELECT a FROM t WHERE b = $1 AND a <> ALL ($2) AND c = $3",
        &[Value(0), Values(1..3), Value(3)]
    )]
    // A place is used again, alone and in another list.
    #[case(
        "SELECT a FROM t WHERE a IN (?1, ?2) OR b IN (?1, ?2) OR c IN (?2, ?3) OR d = ?1",
        "SELECT a FROM t WHERE a = ANY ($1) OR b = ANY ($1) OR c = ANY ($2) OR d = $3",
        &[Values(0..2), Values(1..3), Value(0)]
    )]
    #[case(
        "SELECT a FROM t WHERE ?1 IS NULL OR a IN (SELECT value FROM json_each(?1))",
        "SELECT a FROM t WHERE $1 IS NULL OR a = ANY ( $2::text[])",
        &[Value(0), Json(0)]
    )]
    #[case(
        "SELECT a FROM t WHERE a NOT IN (SELECT \"value\" FROM json_each(?2)) AND b = ?1",
        "SELECT a FROM t WHERE a <> ALL ( $1::text[]) AND b = $2",
        &[Json(1), Value(0)]
    )]
    // As a table, with an alias or without.
    #[case(
        "SELECT t.a FROM json_each(?1) AS page CROSS JOIN t ON t.b = page.value",
        "SELECT t.a FROM unnest($1::text[] COLLATE \"C\") AS page(value) JOIN t ON t.b = page.value",
        &[Json(0)]
    )]
    #[case(
        "SELECT t.*, k.value, COUNT(*) FROM t LEFT JOIN json_each(?) k ON k.value = t.\"key\"",
        "SELECT t.*, k.value, COUNT(*) FROM t LEFT JOIN unnest($1::text[] COLLATE \"C\") k(value) ON k.value = t.\"key\"",
        &[Json(0)]
    )]
    #[case(
        "WITH page(a) AS (SELECT value FROM json_each(?)) SELECT * FROM page",
        "WITH page(a) AS (SELECT value FROM unnest($1::text[] COLLATE \"C\") AS json_each(value)) SELECT * FROM page",
        &[Json(0)]
    )]
    #[case(
        "SELECT a FROM t WHERE a COLLATE NOCASE IN (SELECT value FROM json_each(?))",
        "SELECT a FROM t WHERE lower(a COLLATE \"C\") IN (SELECT lower(value COLLATE \"C\") FROM unnest($1::text[] COLLATE \"C\") AS json_each(value))",
        &[Json(0)]
    )]
    // What is no list of binds: a text in quotes, a comment, a query of its own.
    #[case(
        "SELECT '(?, ?)' FROM t WHERE a IN (SELECT b FROM u WHERE b IN (?, ?)) -- IN (?, ?)",
        "SELECT '(?, ?)' FROM t WHERE a IN (SELECT b FROM u WHERE b = ANY ($1))",
        &[Values(0..2)]
    )]
    fn a_list_is_one_parameter(
        #[case] sqlite: &str,
        #[case] postgres: &str,
        #[case] params: &[Param],
    ) {
        assert_eq!(
            render_as(sqlite, true),
            Ok((postgres.to_owned(), params.to_vec()))
        );
        // The text for a list that has no array takes the binds as they are.
        let (_, each) = render_as(sqlite, false).expect("rendered");
        assert_eq!(each, []);
    }

    /// These keep the text they have without arrays.
    #[rstest]
    #[case("SELECT a FROM t WHERE a IN (?)")]
    #[case("SELECT a FROM t WHERE a IN ()")]
    #[case("SELECT a FROM t WHERE a IN (?, 'b')")]
    #[case("SELECT a FROM t WHERE a IN (?, ? + 1)")]
    #[case("SELECT a FROM t WHERE a IN (? + ?)")]
    #[case("SELECT a FROM t WHERE a IN (?2, ?1)")]
    #[case("SELECT a FROM t WHERE a IN (?1, ?1)")]
    #[case("SELECT a FROM t WHERE a COLLATE NOCASE IN (?, ?)")]
    #[case("SELECT a FROM t WHERE (a, b) IN (VALUES (?, ?), (?, ?))")]
    #[case("SELECT max(a, ?), coalesce(?, ?) FROM t")]
    #[case("INSERT INTO t (a, b) VALUES (?, ?)")]
    // The position in the list, or every column.
    #[case("SELECT value FROM json_each(?) ORDER BY key")]
    #[case("SELECT j.value FROM json_each(?) j ORDER BY j.key")]
    #[case("SELECT a FROM t WHERE a IN (SELECT key FROM json_each(?))")]
    #[case("SELECT * FROM json_each(?)")]
    #[case("SELECT json_extract(j.value, '$[0]') FROM json_each(?) j")]
    #[case("SELECT t.a, j.* FROM t, json_each(?) j")]
    // A list out of a column, or a part of a document.
    #[case("SELECT value FROM t, json_each(t.a)")]
    #[case("SELECT value FROM json_each(?, '$.a')")]
    #[case("SELECT value FROM json_each(json_array(?))")]
    fn another_form_stays_as_it_is(#[case] sqlite: &str) {
        let (text, params) = render_as(sqlite, true).expect("rendered");
        assert_eq!(params, []);
        assert_eq!(Ok((text, params)), render_as(sqlite, false));
    }

    /// A list of any length has one text.
    #[test]
    fn the_text_is_the_same_for_every_length() {
        let text = |count: usize| {
            let places = vec!["?"; count].join(", ");
            render(&format!("SELECT a FROM t WHERE a IN ({places})"))
        };
        assert_eq!(text(2), text(256));
        assert_eq!(text(2), text(5_000));
    }

    #[rstest]
    #[case(
        r#"SELECT r.value FROM "BaseItems" b CROSS JOIN json_each(json_array(b."ParentId", "OwnerId")) r"#,
        r#"SELECT r.value FROM "BaseItems" b CROSS JOIN unnest(ARRAY[b."ParentId", "OwnerId"]::text[] COLLATE "C") r(value)"#
    )]
    #[case(
        r#"SELECT value FROM t, json_each(json_array(t."Id")) WHERE value <> 'a'"#,
        r#"SELECT value FROM t, unnest(ARRAY[t."Id"]::text[] COLLATE "C") AS json_each(value) WHERE value <> 'a'"#
    )]
    // Not every value is surely a text, or more than the value is read.
    #[case(
        r#"SELECT r.value FROM t, json_each(json_array(t."Id", t."Name")) r"#,
        r#"SELECT r.value FROM t, ferrofin_json_each(json_build_array(t."Id", t."Name")) r"#
    )]
    #[case(
        r#"SELECT r.key FROM t, json_each(json_array(t."Id")) r"#,
        r#"SELECT r.key FROM t, ferrofin_json_each(json_build_array(t."Id")) r"#
    )]
    fn a_list_of_a_rows_ids_is_an_array(#[case] sqlite: &str, #[case] postgres: &str) {
        assert_eq!(render(sqlite).as_deref(), Ok(postgres));
    }
}
