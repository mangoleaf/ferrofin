//! Recursive queries: `WITH RECURSIVE x AS (a UNION b)`, where `b` reads `x`.

use std::ops::Range;

use super::rules::{join_condition, joined_row_by_row};
use super::statement::{Source, Statement};
use super::token::Kind;

/// Runs the rules on every query that reads itself.
pub(super) fn recursive_queries(statement: &mut Statement<'_>) -> Result<(), String> {
    for open in 0..statement.len() {
        let Some(name) = with_name(statement, open) else {
            continue;
        };
        let parts = parts(statement, open);
        let reads: Vec<Vec<Source<'_>>> = parts
            .iter()
            .map(|part| statement.reads(part.clone(), name))
            .collect();
        let Some(first) = reads.iter().position(|reads| !reads.is_empty()) else {
            continue;
        };
        for part in &parts[..first] {
            bound_starts(statement, part.clone());
        }
        if parts.len() - first > 1 {
            one_part(statement, name, open, &parts[first..], &reads[first..])?;
        } else if let [read] = reads[first].as_slice() {
            first_join(statement, read);
        }
    }
    Ok(())
}

/// The name a `WITH` gives the query in the bracket at `open`.
fn with_name<'a>(statement: &Statement<'a>, open: usize) -> Option<&'a str> {
    if !statement.symbol(open, "(") {
        return None;
    }
    let mut at = open.checked_sub(1)?;
    if statement.word(at, "MATERIALIZED") {
        at = at.checked_sub(1)?;
        if statement.word(at, "NOT") {
            at = at.checked_sub(1)?;
        }
    }
    if !statement.word(at, "AS") {
        return None;
    }
    at = at.checked_sub(1)?;
    if statement.symbol(at, ")") {
        at = statement.partner(at)?.checked_sub(1)?;
    }
    statement.name(at)
}

/// The queries `UNION` joins in the bracket at `open`.
fn parts(statement: &Statement<'_>, open: usize) -> Vec<Range<usize>> {
    let end = statement.after(open) - 1;
    let mut found = Vec::new();
    let mut start = open + 1;
    for at in statement.level(start..end) {
        if statement.word(at, "UNION") {
            found.push(start..at);
            start = at + 1 + usize::from(statement.word(at + 1, "ALL"));
        }
    }
    found.push(start..end);
    found
}

/// A bind the recursion starts from gets the collation every column of the schema
/// has, `"C"`. A bind has the database's, and PostgreSQL refuses a recursion whose
/// two parts have different ones.
///
/// This is for a text. PostgreSQL refuses the statement when a number is bound,
/// because a number has no collation, and no rule here can tell that one is.
fn bound_starts(statement: &mut Statement<'_>, part: Range<usize>) {
    let binds: Vec<Range<usize>> = statement
        .level(part)
        .filter(|&at| statement.word(at, "SELECT"))
        .flat_map(|select| statement.select_list(select))
        .filter(|item| item.len() == 1 && statement.is(item.start, Kind::Placeholder))
        .collect();
    for bind in binds {
        statement.wrap(bind, "", " COLLATE \"C\"");
    }
}

/// Makes PostgreSQL read `t` once for each row of the recursion `x` in
/// `FROM x JOIN t y ON c`, as SQLite does. An index of `t` has to answer `c`.
///
/// PostgreSQL has no statistics of `x`. It expects ten times as many rows as the
/// recursion starts from, and it takes any list of ids for 200. So it read all of
/// `"BaseItems"` to find the few rows above one item. Any other join stays as it is.
fn first_join(statement: &mut Statement<'_>, read: &Source<'_>) {
    let mut join = read.at + 1;
    if statement.word(join, "AS") {
        join += 1;
    }
    if statement.name(join).is_some() {
        join += 1;
    }
    if statement.word(read.at.wrapping_sub(1), "FROM")
        && statement.word(join, "JOIN")
        && let Some(on) = join_condition(statement, join)
        && joined_row_by_row(statement, join, on)
    {
        statement.replace(join, "CROSS JOIN");
    }
}

/// `x AS (a UNION b UNION c)` where both `b` and `c` read `x`. PostgreSQL has one
/// part do that, so they become one, which runs both on each row of `x`:
///
/// ```sql
/// x AS (a UNION SELECT "step".* FROM x AS "row" CROSS JOIN LATERAL (b UNION c) AS "step")
/// ```
///
/// with `(SELECT "row".*)` in the place of `x` in both. That is what SQLite does
/// too: it takes one row at a time and runs every part on it. The set that is
/// left is the same in any order.
///
/// Refused is what would not be that: a part that reads `x` twice or in a
/// subquery, and a `UNION ALL`, an `ORDER BY` or a `LIMIT`, which count or order
/// the rows of the whole recursion.
fn one_part(
    statement: &mut Statement<'_>,
    name: &str,
    open: usize,
    parts: &[Range<usize>],
    reads: &[Vec<Source<'_>>],
) -> Result<(), String> {
    let mut each_row = Vec::new();
    for reads in reads {
        let [read] = reads.as_slice() else {
            return Err(format!(
                "several parts of the recursive query {name}, one of which reads it other than once"
            ));
        };
        if read.parent != Some(open) {
            return Err(format!("the recursive query {name} read in a subquery"));
        }
        each_row.push(read.at);
    }
    let end = statement.after(open) - 1;
    if statement
        .level(open + 1..end)
        .any(|at| statement.any_word(at, &["ALL", "ORDER", "LIMIT"]))
    {
        return Err(format!(
            "UNION ALL, ORDER BY or LIMIT with several parts of the recursive query {name}"
        ));
    }
    for at in each_row {
        let has_alias = statement.word(at + 1, "AS") || statement.name(at + 1).is_some();
        let alias = if has_alias {
            String::new()
        } else {
            format!(" AS \"{name}\"")
        };
        statement.replace(at, &format!("(SELECT \"row\".*){alias}"));
    }
    statement.wrap(
        parts[0].start..end,
        &format!("SELECT \"step\".* FROM \"{name}\" AS \"row\" CROSS JOIN LATERAL ("),
        ") AS \"step\"",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::render;

    #[rstest]
    #[case(
        r#"WITH RECURSIVE chain(id, depth) AS (SELECT ?1, 0 UNION ALL SELECT bi."ParentId", c.depth + 1 FROM chain c JOIN "BaseItems" bi ON bi."Id" = c.id) SELECT id FROM chain"#,
        r#"WITH RECURSIVE chain(id, depth) AS (SELECT $1 COLLATE "C", 0 UNION ALL SELECT bi."ParentId", c.depth + 1 FROM chain c CROSS JOIN LATERAL (SELECT * FROM "BaseItems" bi WHERE bi."Id" = c.id OFFSET 0) AS bi) SELECT id FROM chain"#
    )]
    // Only the first join, and the condition ends where the next part begins.
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT u.a FROM x JOIN t AS y ON y.b = x.a JOIN u ON u.b = y.a WHERE u.c = ?) SELECT a FROM x",
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT u.a FROM x CROSS JOIN LATERAL (SELECT * FROM t AS y WHERE y.b = x.a OFFSET 0) AS y JOIN u ON u.b = y.a WHERE u.c = $1) SELECT a FROM x"
    )]
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM x AS c JOIN t y ON y.b = c.a) SELECT a FROM x",
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM x AS c CROSS JOIN LATERAL (SELECT * FROM t y WHERE y.b = c.a OFFSET 0) AS y) SELECT a FROM x"
    )]
    // Any other keeps its text: another table first, another join, no `ON`, no alias.
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM t AS y JOIN x ON y.b = x.a) SELECT a FROM x",
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM t AS y JOIN x ON y.b = x.a) SELECT a FROM x"
    )]
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM x LEFT JOIN t AS y ON y.b = x.a) SELECT a FROM x",
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM x LEFT JOIN t AS y ON y.b = x.a) SELECT a FROM x"
    )]
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM x INNER JOIN t AS y ON y.b = x.a) SELECT a FROM x",
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM x INNER JOIN t AS y ON y.b = x.a) SELECT a FROM x"
    )]
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM x, t AS y WHERE y.b = x.a) SELECT a FROM x",
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT y.a FROM x, t AS y WHERE y.b = x.a) SELECT a FROM x"
    )]
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT t.a FROM x JOIN t ON t.b = x.a) SELECT a FROM x",
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT t.a FROM x JOIN t ON t.b = x.a) SELECT a FROM x"
    )]
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT t.a FROM x JOIN t WHERE t.b = x.a) SELECT a FROM x",
        "WITH RECURSIVE x(a) AS (SELECT b FROM s UNION SELECT t.a FROM x JOIN t WHERE t.b = x.a) SELECT a FROM x"
    )]
    // Not a bind that starts no recursion, nor one inside an expression.
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT ?1), y(a) AS (SELECT coalesce(?1, b) FROM t UNION SELECT a FROM y) SELECT a FROM y",
        "WITH RECURSIVE x(a) AS (SELECT $1), y(a) AS (SELECT coalesce($1, b) FROM t UNION SELECT a FROM y) SELECT a FROM y"
    )]
    #[case(
        "WITH RECURSIVE x(a) AS (SELECT ? UNION SELECT u.a FROM x JOIN u ON u.b = x.a UNION SELECT v.a FROM x AS f JOIN v ON v.b = f.a WHERE v.c = ?) SELECT a FROM x",
        r#"WITH RECURSIVE x(a) AS (SELECT $1 COLLATE "C" UNION SELECT "step".* FROM "x" AS "row" CROSS JOIN LATERAL (SELECT u.a FROM (SELECT "row".*) AS "x" JOIN u ON u.b = x.a UNION SELECT v.a FROM (SELECT "row".*) AS f JOIN v ON v.b = f.a WHERE v.c = $2) AS "step") SELECT a FROM x"#
    )]
    fn a_recursive_query_has_one_part_that_reads_it(#[case] sqlite: &str, #[case] postgres: &str) {
        assert_eq!(render(sqlite).as_deref(), Ok(postgres));
    }

    const ALL_OR_ORDER: &str =
        "UNION ALL, ORDER BY or LIMIT with several parts of the recursive query x";

    #[rstest]
    #[case(
        "SELECT a FROM x UNION SELECT f.a FROM x f JOIN x g ON g.a = f.a",
        "several parts of the recursive query x, one of which reads it other than once"
    )]
    #[case(
        "SELECT a FROM x UNION SELECT a FROM u",
        "several parts of the recursive query x, one of which reads it other than once"
    )]
    #[case(
        "SELECT a FROM x UNION SELECT a FROM u WHERE a IN (SELECT a FROM x)",
        "the recursive query x read in a subquery"
    )]
    #[case("SELECT a FROM x UNION ALL SELECT a + 1 FROM x", ALL_OR_ORDER)]
    #[case("SELECT a FROM x UNION SELECT a + 1 FROM x ORDER BY 1", ALL_OR_ORDER)]
    #[case("SELECT a FROM x UNION SELECT a + 1 FROM x LIMIT 9", ALL_OR_ORDER)]
    fn parts_that_are_not_run_row_by_row_are_refused(#[case] parts: &str, #[case] cause: &str) {
        let sql = format!("WITH RECURSIVE x(a) AS (SELECT a FROM t UNION {parts}) SELECT a FROM x");
        assert_eq!(render(&sql).expect_err(&sql).cause, cause);
    }
}
