//! Five forms the item queries take that need another text on PostgreSQL: a column beside
//! a `MIN`, a list of ids, the ids a user's tags reach, the first rows of several lists,
//! and a `CROSS JOIN` that keeps a page's order.

use std::ops::Range;

use super::rules::{aggregates, branches, is_rowid};
use super::statement::{Comparison, Statement};
use super::token::Kind;

/// Where the query of the `SELECT` at `select` ends.
fn end_of(statement: &Statement<'_>, select: usize) -> usize {
    statement
        .level(select + 1..statement.len())
        .find(|&at| statement.closes(at) || statement.word(at, "UNION"))
        .unwrap_or(statement.len())
}

/// Where the first of `words` is in the query of the `SELECT` at `select`, and in
/// no query inside it.
fn clause(statement: &Statement<'_>, select: usize, words: &[&str]) -> Option<usize> {
    statement
        .level(select + 1..end_of(statement, select))
        .find(|&at| statement.any_word(at, words))
}

/// Whether the rows of the `SELECT` at `select` are not simply those it finds: a
/// `DISTINCT` or a `UNION` makes others of them.
fn is_combined(statement: &Statement<'_>, select: usize) -> bool {
    statement.word(select + 1, "DISTINCT")
        || statement.word(end_of(statement, select), "UNION")
        || statement.any_word(select.wrapping_sub(1), &["UNION", "ALL"])
}

/// `a UNION ALL b ORDER BY k LIMIT ?`: each arm gets the order and the limit too, which
/// can be a `(SELECT ?)`. SQLite reads each arm in that order off an index, merges them,
/// and stops at the limit. PostgreSQL plans an arm without what is around it: it reads and
/// sorts all its rows.
///
/// A name in the order of the whole means one column of the result by its place, in an arm
/// the arm's own column of that name. So each arm has to have the name, spelled the same,
/// once and in the same place.
pub(super) fn first_of_each_arm(statement: &mut Statement<'_>) {
    const CLAUSES: [&str; 6] = ["SELECT", "UNION", "INTERSECT", "EXCEPT", "ORDER", "LIMIT"];
    let clauses = statement.level(0..statement.len());
    let clauses: Vec<_> = clauses
        .filter(|&at| statement.any_word(at, &CLAUSES))
        .collect();
    let [arms @ .., order, limit] = clauses.as_slice() else {
        return;
    };
    let is_arm = |(n, &at): (usize, &usize)| {
        if n % 2 == 0 {
            statement.word(at, "SELECT")
        } else {
            statement.word(at, "UNION") && statement.word(at + 1, "ALL")
        }
    };
    let is_number = |at| statement.is(at, Kind::Placeholder) || statement.is(at, Kind::Number);
    let is_queried = statement.word(limit + 2, "SELECT") && is_number(limit + 3);
    let last = if is_queried { limit + 4 } else { limit + 1 };
    let is_the_form = arms.len() > 2
        && arms.len() % 2 == 1
        && arms[0] == 0
        && arms.iter().enumerate().all(is_arm)
        && statement.word(*order, "ORDER")
        && statement.word(*limit, "LIMIT")
        && (is_queried || is_number(last))
        && last + 1 == statement.len();
    if !is_the_form {
        return;
    }
    let columns = arms
        .iter()
        .step_by(2)
        .map(|&select| named_columns(statement, select));
    let Some(columns) = columns.collect::<Option<Vec<_>>>() else {
        return;
    };
    let is_one_column = |key: Range<usize>| {
        let is_name = key.len() == 1
            || (key.len() == 2 && statement.any_word(key.start + 1, &["ASC", "DESC"]));
        let place = |arm: &Vec<_>| {
            let mut places = (0..arm.len()).filter(|&at| arm[at] == statement.text(key.start));
            places.next().filter(|_| places.next().is_none())
        };
        let first = place(&columns[0]).filter(|_| is_name);
        first.is_some() && columns.iter().all(|arm| place(arm) == first)
    };
    if !statement
        .split(order + 2..*limit)
        .into_iter()
        .all(is_one_column)
    {
        return;
    }
    let first = format!(" {})", statement.written(*order..statement.len()));
    for arm in 0..=arms.len() / 2 {
        let end = arms.get(2 * arm + 1).unwrap_or(order);
        statement.wrap(arms[2 * arm]..*end, "(", &first);
    }
}

/// The names of the columns the `SELECT` at `select` gives, in order and as written, so
/// with their quotes. `None` when one is an expression without a name, which PostgreSQL
/// may name after a column in it, or a `*`.
fn named_columns<'a>(statement: &Statement<'a>, select: usize) -> Option<Vec<&'a str>> {
    let from = clause(statement, select, &["FROM"])?;
    let items = statement.split(select + 1..from).into_iter();
    items
        .map(|item| {
            let last = item.end - 1;
            let has_as = item.len() > 2 && statement.word(last - 1, "AS");
            let is_named =
                column(statement, &item).is_some() || (has_as && statement.name(last).is_some());
            is_named.then(|| statement.text(last))
        })
        .collect()
}

/// `SELECT a, MIN(e) FROM t GROUP BY k`: SQLite takes `a` from the row that has
/// the minimum, which is the first of its group in the order of `e`. So this is
/// `SELECT DISTINCT ON (k) a, e FROM t ORDER BY k, e`.
///
/// Two rows of a group must not have the same minimum, nor all rows NULL. Of two
/// with the same, SQLite takes the first row it reads; of a group of NULLs, the
/// last. Which row that is depends on the index it scans, so no text for PostgreSQL
/// can say it. The rule refuses every `e` but one that is never NULL and in no two
/// rows the same ([`is_own`]).
pub(super) fn columns_beside_min(statement: &mut Statement<'_>) -> Result<(), String> {
    for select in 0..statement.len() {
        if !statement.word(select, "SELECT") {
            continue;
        }
        let Some(group) = clause(statement, select, &["GROUP"]) else {
            continue;
        };
        let last = clause(statement, select, &["HAVING", "ORDER", "LIMIT"]);
        let keys = group + 2..last.unwrap_or_else(|| end_of(statement, select));
        let grouped = statement.split(keys.clone());
        let items = statement.select_list(select);
        let calls = aggregates(statement, select, statement.parent(select));
        let beside = items
            .iter()
            .filter_map(|item| column(statement, item))
            .any(|name| {
                let mut grouped = grouped.iter().filter_map(|key| column(statement, key));
                !grouped.any(|key| key == name)
            });
        if !beside
            || !calls
                .iter()
                .any(|&at| statement.any_word(at, &["MIN", "MAX"]))
        {
            continue;
        }
        let min = calls[0];
        let whole = min..statement.after(min + 1);
        let is_the_form = calls.len() == 1
            && statement.word(min, "MIN")
            && items.contains(&whole)
            && last.is_none()
            && !is_combined(statement, select)
            // `DISTINCT ON` and `ORDER BY` look a name without a table up in the select
            // list first, SQLite's `GROUP BY` in the tables.
            && grouped
                .iter()
                .all(|key| key.len() == 3 && column(statement, key).is_some());
        if !is_the_form {
            return Err(
                "a column beside MIN or MAX in another form than SELECT a, MIN(b) FROM t GROUP BY t.c"
                    .to_owned(),
            );
        }
        let value = min + 2..whole.end - 1;
        if !is_own(statement, value.clone()) {
            return Err(
                "a column beside the MIN of what two items can share: end it in the item's \"Id\""
                    .to_owned(),
            );
        }
        let distinct = format!(" DISTINCT ON ({})", statement.written(keys.clone()));
        let then = format!(", {}", statement.written(value));
        statement.wrap(select..select + 1, "", &distinct);
        statement.drop(min..min + 2);
        statement.drop(whole.end - 1..whole.end);
        statement.replace(group, "ORDER");
        statement.wrap(keys, "", &then);
    }
    Ok(())
}

/// The name of the column that is all of `range`.
fn column<'a>(statement: &Statement<'a>, range: &Range<usize>) -> Option<&'a str> {
    let last = range.end.checked_sub(1)?;
    statement
        .name(last)
        .filter(|_| range.len() == 1 || (range.len() == 3 && statement.is_qualified(last)))
}

/// Whether no two rows the query reads can have the same value in `range`, nor NULL
/// there. That is `"Id"` where the query reads `"BaseItems"` and nothing else, by
/// itself or put after a `CASE` that gives a literal text in every case.
fn is_own(statement: &Statement<'_>, range: Range<usize>) -> bool {
    let range = statement.bare(range);
    if range.len() < 3 {
        return false;
    }
    let (table, id) = (range.end - 3, range.end - 1);
    let sources = statement.sources_around(id);
    let [item] = sources.as_slice() else {
        return false;
    };
    let is_id = item.table == Some("BaseItems")
        && item.alias == statement.name(table)
        && statement.is_qualified(id)
        && statement.name(id) == Some("Id");
    let case = range.start;
    let is_behind_text = || {
        let end = table - 1;
        statement.symbol(end, "||")
            && statement.word(case, "CASE")
            && statement.after(case) == end
            && statement
                .level(case + 1..end)
                .any(|at| statement.word(at, "ELSE"))
            && branches(statement, case)
                .iter()
                .all(|text| text.len() == 1 && statement.is(text.start, Kind::Text))
    };
    is_id && (range.len() == 3 || is_behind_text())
}

/// `"Id" IN (SELECT "rep" FROM …)`, the items that stand for their groups: SQLite
/// makes the list once and reads the items it names. PostgreSQL may turn an `IN`
/// into a join and, for a page, read every item in the page's order to look each up
/// in the list. It builds an array once, and finds the items by the index on their
/// ids.
///
/// So too `… OR "Id" IN (SELECT "ChildId" FROM …)`, the items a folder links to beside
/// those in it. PostgreSQL finds the rows of an `OR` by index only when each side has
/// values to look up. An array is that. With the query it reads every item.
///
/// Only speed is at stake, so any other `IN` stays one: without an index on the
/// column, each row would read the whole array.
pub(super) fn array_of_ids(statement: &mut Statement<'_>, comparison: &Comparison) {
    let list = &comparison.right;
    let select = list.start + 1;
    let gives = |name| {
        statement.word(select, "SELECT")
            && matches!(
                statement.select_list(select).as_slice(),
                [only] if column(statement, only) == Some(name)
            )
    };
    let before = comparison.left.start.wrapping_sub(1);
    let is_in_or = statement.word(before, "OR") || statement.word(list.end, "OR");
    if (gives("rep") || (is_in_or && gives("ChildId")))
        && comparison.left.end == comparison.at
        && column(statement, &comparison.left) == Some("Id")
    {
        statement.replace(comparison.at, "= ANY");
        statement.wrap(list.clone(), "(ARRAY", ")");
    }
}

/// `x [NOT] IN (SELECT tag_map."ItemId" FROM …)`, and the same of `tag_parent`: the
/// items that a user's blocked or allowed tags reach, which can be half the library.
/// PostgreSQL's text collects these ids in an array first.
///
/// Without it, PostgreSQL looks `x` up by hash only if it expects the ids to fit into
/// its memory for that, and else goes through all of them for each item. And 19 can
/// turn `NOT IN` into an anti join: if it expects few ids, that is a nested loop, which
/// also compares each item with each id. Of an array it always expects ten ids, and it
/// makes no join of it.
///
/// Two more changes, which belong together:
///
/// - Inside the `tag_parent` list, `tag_parent."ParentItemId" IN (SELECT tag_map."ItemId" …)`
///   becomes `= ANY (ARRAY(…))`, so one read of the index finds the items below all tagged
///   folders, not one read for each.
/// - `x NOT IN (…)` becomes `NULLIF(x NOT IN (…), false) IS NOT NULL`. PostgreSQL expects
///   half of the items to pass the plain check, and also one with `IS TRUE`, but nearly all
///   to pass this one. A blocked tag has four such checks: on the item, its series, its
///   library and the folders above it. After four halves PostgreSQL expects few items, so
///   it starts from the items, even if the query also names a genre that has fewer.
///
/// The films of a genre, for a user with a rare blocked tag (PostgreSQL 19, 33,000 items):
/// 13 ms with neither change, 150 with only the first, 6 with both.
///
/// As in SQLite's text, a NULL among the ids never shows an item, and with `NOT IN` it
/// hides every item. But the new form is then false, where `NOT IN` is NULL. A `WHERE`
/// drops the item either way; a `NOT (…)` around the check would show it. That never
/// happens: `append_inherited_tags` in `ferrofin-core`, the one place that writes these
/// lists, only adds them with `AND` to the `WHERE` of a query.
pub(super) fn tagged_ids(statement: &mut Statement<'_>, comparison: &Comparison) {
    let list = comparison.right.clone();
    let select = list.start + 1;
    let is_of_tags = |range: &Range<usize>| {
        range.len() == 3
            && column(statement, range).is_some()
            && matches!(statement.name(range.start), Some("tag_map" | "tag_parent"))
    };
    if !statement.word(select, "SELECT")
        || !matches!(statement.select_list(select).as_slice(), [only] if is_of_tags(only))
    {
        return;
    }
    // `at` is the `IN`, so with `NOT IN` a word stands between it and the left side.
    let is_not_in = comparison.left.end != comparison.at;
    if !is_of_tags(&comparison.left) {
        statement.wrap(list.clone(), "(SELECT unnest(ARRAY", "))");
        if is_not_in {
            let check = comparison.left.start..list.end;
            statement.wrap(check, "NULLIF(", ", false) IS NOT NULL");
        }
    } else if !is_not_in {
        statement.replace(comparison.at, "= ANY");
        statement.wrap(list, "(ARRAY", ")");
    }
}

/// `SELECT … FROM (SELECT … ORDER BY … LIMIT ?) AS page CROSS JOIN t ON …`: SQLite
/// keeps a `CROSS JOIN`'s first table the outer loop, so the rows come in the
/// page's order. PostgreSQL joins in any, so its text numbers the page's rows, with
/// `(SELECT "page".*, ROW_NUMBER() OVER () AS "Place" FROM (…) AS "page")` in the
/// place of the page, and sorts by the number.
///
/// An empty `OVER ()` numbers the rows as it reads them, in an order PostgreSQL
/// leaves open. Here it reads them from a `LIMIT`, whose rows are in the order of
/// the `ORDER BY` below it, and one process does both: a window over all rows is
/// never split among workers. So nothing comes between the two that could reorder
/// them, which `tests/postgres_shapes.rs` checks in the plan. To repeat the page's
/// sort keys outside instead would evaluate them twice, and a random key gives
/// another number each time.
pub(super) fn joined_pages(statement: &mut Statement<'_>) -> Result<(), String> {
    for select in 0..statement.len() {
        if !statement.word(select, "SELECT") {
            continue;
        }
        let Some(open) = clause(statement, select, &["FROM"]).map(|from| from + 1) else {
            continue;
        };
        let end = statement.after(open);
        let has = |word| {
            let mut inside = statement.level(open + 1..end - 1);
            inside.any(|at| statement.word(at, word))
        };
        if !statement.symbol(open, "(") || !has("ORDER") || !has("LIMIT") {
            continue;
        }
        let named = if statement.word(end, "AS") {
            end + 1
        } else {
            end
        };
        let alias = statement.name(named);
        let join = if alias.is_some() { named + 1 } else { end };
        if !statement.word(join, "CROSS") || clause(statement, select, &["ORDER"]).is_some() {
            continue;
        }
        let whole = select..end_of(statement, select);
        let gives_all_columns = statement.select_list(select).iter().any(|item| {
            statement.symbol(item.end - 1, "*")
                && (item.len() == 1 || statement.name(item.start) == alias)
        });
        let alias = alias
            .filter(|_| {
                !gives_all_columns
                    && !is_combined(statement, select)
                    && joins_one_row(statement, join..whole.end, alias)
                    && aggregates(statement, select, statement.parent(select)).is_empty()
            })
            .ok_or(
                "a CROSS JOIN that keeps a page's order, in another form than SELECT t.* FROM (…) AS page CROSS JOIN t AS t ON t.rowid = page.c",
            )?;
        statement.wrap(
            open..end,
            "(SELECT \"page\".*, ROW_NUMBER() OVER () AS \"Place\" FROM ",
            " AS \"page\")",
        );
        statement.wrap(whole, "", &format!(" ORDER BY \"{alias}\".\"Place\""));
    }
    Ok(())
}

/// Whether `join` is `CROSS JOIN t AS x ON x.rowid = page.c` and nothing more. That
/// finds one row at most for each of the page's; of several, SQLite gives the order
/// of the index it finds them by, which the page's numbers do not say.
fn joins_one_row(statement: &Statement<'_>, join: Range<usize>, page: Option<&str>) -> bool {
    let at = |n| join.start + n;
    join.len() == 13
        && statement.word(at(1), "JOIN")
        && statement.word(at(3), "AS")
        && statement.word(at(5), "ON")
        && statement.name(at(6)) == statement.name(at(4))
        && statement.symbol(at(7), ".")
        && is_rowid(statement, at(8))
        && statement.symbol(at(9), "=")
        && statement.name(at(10)) == page
        && statement.is_qualified(at(12))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::render;

    /// Each arm finds no more rows than the whole can need, a number or a bind.
    #[rstest]
    #[case("60", "60")]
    #[case("?", "$2")]
    #[case("(SELECT 60)", "(SELECT 60)")]
    #[case("(SELECT ?)", "(SELECT $2)")]
    fn each_arm_gets_the_limit(#[case] limit: &str, #[case] first: &str) {
        let sqlite = format!(
            r#"SELECT a.x AS "K", n FROM a WHERE a.y = ? UNION ALL SELECT "K", n FROM b UNION ALL SELECT "K", n FROM c ORDER BY "K" DESC, n LIMIT {limit}"#
        );
        let first = format!(r#"ORDER BY "K" DESC NULLS LAST, n NULLS FIRST LIMIT {first}"#);
        let postgres = format!(
            r#"(SELECT a.x AS "K", n FROM a WHERE a.y = $1 {first}) UNION ALL (SELECT "K", n FROM b {first}) UNION ALL (SELECT "K", n FROM c {first}) {first}"#
        );
        assert_eq!(render(&sqlite), Ok(postgres));
    }

    /// Where an arm could lose a row the whole needs, or has no such column.
    #[rstest]
    #[case("SELECT k FROM a UNION SELECT k FROM b ORDER BY k LIMIT 5")]
    #[case("SELECT k FROM a UNION ALL SELECT k FROM b ORDER BY k")]
    #[case("SELECT k FROM a UNION ALL SELECT k FROM b LIMIT 5")]
    #[case("SELECT k FROM a UNION ALL SELECT k FROM b ORDER BY k LIMIT 5 OFFSET 5")]
    #[case("SELECT k FROM a UNION ALL SELECT k FROM b ORDER BY k LIMIT (SELECT 5) OFFSET 5")]
    #[case("SELECT k FROM a UNION ALL SELECT j FROM b ORDER BY k LIMIT 5")]
    #[case("SELECT k FROM a UNION ALL SELECT k FROM b ORDER BY 1 LIMIT 5")]
    #[case("SELECT 1 FROM (SELECT k FROM a UNION ALL SELECT k FROM b ORDER BY k LIMIT 5) x")]
    #[case("SELECT j AS k, n FROM a UNION ALL SELECT n, j AS k FROM b ORDER BY k LIMIT 5")]
    #[case("SELECT k, n FROM a UNION ALL SELECT k, 1 - n FROM b ORDER BY n LIMIT 5")]
    #[case("SELECT k, n FROM a UNION ALL SELECT n AS k, k FROM b ORDER BY k LIMIT 5")]
    #[case(r#"SELECT k AS "K" FROM a UNION ALL SELECT K FROM b ORDER BY "K" LIMIT 5"#)]
    #[case("SELECT * FROM a UNION ALL SELECT * FROM b ORDER BY k LIMIT 5")]
    fn no_other_union_does(#[case] sqlite: &str) {
        let text = render(sqlite).expect("rendered");
        let count = |of| text.matches(of).count();
        assert!(count("ORDER BY") < 2 && count("LIMIT") < 2, "{text}");
    }

    #[rstest]
    #[case(
        r#"SELECT bi."Id", bi."Name", MIN(CASE WHEN bi."PrimaryVersionId" IS NULL THEN '0' ELSE '1' END || bi."Id") FROM "BaseItems" AS bi WHERE bi."Type" = ? GROUP BY bi."PresentationUniqueKey""#,
        r#"SELECT DISTINCT ON (bi."PresentationUniqueKey") bi."Id", bi."Name", CASE WHEN bi."PrimaryVersionId" IS NULL THEN '0' ELSE '1' END || bi."Id" FROM "BaseItems" AS bi WHERE bi."Type" = $1 ORDER BY bi."PresentationUniqueKey", CASE WHEN bi."PrimaryVersionId" IS NULL THEN '0' ELSE '1' END || bi."Id""#
    )]
    #[case(
        "WITH reps AS (SELECT MIN(bi.Id) AS rep, bi.Name FROM BaseItems bi GROUP BY bi.Type, bi.Album) SELECT rep FROM reps",
        r#"WITH reps AS (SELECT DISTINCT ON (bi."Type", bi."Album") bi."Id" AS rep, bi."Name" FROM "BaseItems" bi ORDER BY bi."Type", bi."Album", bi."Id") SELECT rep FROM reps"#
    )]
    // No column beside it but the groups' own.
    #[case(
        "SELECT a, t.b, MIN(c) FROM t GROUP BY a, b HAVING COUNT(*) > 1",
        "SELECT a, t.b, MIN(c) FROM t GROUP BY a, b HAVING COUNT(*) > 1"
    )]
    fn the_columns_beside_a_min_are_its_rows(#[case] sqlite: &str, #[case] postgres: &str) {
        assert_eq!(render(sqlite).as_deref(), Ok(postgres));
    }

    #[rstest]
    #[case(r#"bi."Name", MAX(bi."Id") FROM "BaseItems" bi GROUP BY bi."Type""#)]
    #[case(r#"bi."Name", MIN(bi."Id"), COUNT(*) FROM "BaseItems" bi GROUP BY bi."Type""#)]
    #[case(r#"bi."Name", MIN(bi."Id") || 'a' FROM "BaseItems" bi GROUP BY bi."Type""#)]
    #[case(
        r#"bi."Name", MIN(bi."Id") FROM "BaseItems" bi GROUP BY bi."Type" HAVING bi."Type" > 'a'"#
    )]
    #[case(r#"bi."Name", MIN(bi."Id") FROM "BaseItems" bi GROUP BY bi."Type" ORDER BY 1"#)]
    #[case(r#"bi."Name", MIN(bi."Id") FROM "BaseItems" bi GROUP BY bi."Type" LIMIT 9"#)]
    #[case(r#"bi."Name", MIN(bi."Id") FROM "BaseItems" bi GROUP BY "Type""#)]
    #[case(r#"bi."Name", MIN(bi."Id") FROM "BaseItems" bi GROUP BY lower(bi."Type")"#)]
    #[case(r#"DISTINCT bi."Name", MIN(bi."Id") FROM "BaseItems" bi GROUP BY bi."Type""#)]
    #[case(r#"bi."Name", MIN(bi."Id") FROM "BaseItems" bi GROUP BY bi."Type" UNION SELECT a, b FROM t"#)]
    #[case(r#"a, b FROM t UNION ALL SELECT bi."Name", MIN(bi."Id") FROM "BaseItems" bi GROUP BY bi."Type""#)]
    fn another_form_beside_a_min_is_refused(#[case] list: &str) {
        let sql = format!("SELECT {list}");
        assert_eq!(
            render(&sql).expect_err(&sql).cause,
            "a column beside MIN or MAX in another form than SELECT a, MIN(b) FROM t GROUP BY t.c"
        );
    }

    #[rstest]
    #[case(r#"bi."SortName""#, r#""BaseItems" bi"#)]
    #[case(r#"bi."Id" || bi."SortName""#, r#""BaseItems" bi"#)]
    // NULL for every row with no `SortName`, and then for one with none of the cases.
    #[case(r#"bi."SortName" || bi."Id""#, r#""BaseItems" bi"#)]
    #[case(
        r#"CASE WHEN bi."IsFolder" = 1 THEN '0' END || bi."Id""#,
        r#""BaseItems" bi"#
    )]
    #[case(
        r#"CASE WHEN bi."IsFolder" = 1 THEN '0' ELSE bi."SortName" END || bi."Id""#,
        r#""BaseItems" bi"#
    )]
    // An item in several rows.
    #[case(
        r#"bi."Id""#,
        r#""BaseItems" bi JOIN "UserData" ud ON ud."ItemId" = bi."Id""#
    )]
    #[case(r#"bi."Id""#, r#""UserData" bi"#)]
    fn the_min_of_what_two_rows_can_share_is_refused(#[case] value: &str, #[case] from: &str) {
        let sql = format!(r#"SELECT bi."Name", MIN({value}) FROM {from} GROUP BY bi."Type""#);
        assert_eq!(
            render(&sql).expect_err(&sql).cause,
            "a column beside the MIN of what two items can share: end it in the item's \"Id\""
        );
    }

    #[rstest]
    #[case(
        r#"SELECT bi.* FROM "BaseItems" AS bi WHERE bi."Id" IN (SELECT "rep" FROM (SELECT MIN(bi."Id") AS "rep" FROM "BaseItems" AS bi GROUP BY bi."Type")) LIMIT 20"#,
        r#"SELECT bi.* FROM "BaseItems" AS bi WHERE bi."Id" = ANY (ARRAY(SELECT "rep" FROM (SELECT MIN(bi."Id") AS "rep" FROM "BaseItems" AS bi GROUP BY bi."Type"))) LIMIT 20"#
    )]
    // The page that is counted too.
    #[case(
        r#"WITH page_reps AS MATERIALIZED (SELECT MIN(bi."Id") AS "rep" FROM "BaseItems" AS bi GROUP BY bi."Type") SELECT bi.*, (SELECT COUNT(*) FROM page_reps) AS "Total" FROM "BaseItems" AS bi WHERE bi."Id" IN (SELECT "rep" FROM page_reps) LIMIT 20"#,
        r#"WITH page_reps AS MATERIALIZED (SELECT MIN(bi."Id") AS "rep" FROM "BaseItems" AS bi GROUP BY bi."Type") SELECT bi.*, (SELECT COUNT(*) FROM page_reps) AS "Total" FROM "BaseItems" AS bi WHERE bi."Id" = ANY (ARRAY(SELECT "rep" FROM page_reps)) LIMIT 20"#
    )]
    fn a_list_of_groups_is_made_once(#[case] sqlite: &str, #[case] postgres: &str) {
        assert_eq!(render(sqlite).as_deref(), Ok(postgres));
    }

    /// No list of groups, or no item looked up in one.
    #[rstest]
    #[case(r#""Id" NOT IN (SELECT "rep" FROM reps)"#)]
    #[case(r#""ParentId" IN (SELECT "rep" FROM reps)"#)]
    #[case(r#""Id" IN (SELECT "ItemId" FROM reps)"#)]
    #[case(r#""Id" IN (SELECT MIN(a) AS "rep" FROM reps)"#)]
    #[case(r#"("Id", a) IN (SELECT "rep", b FROM reps)"#)]
    #[case(r#""Id" IN ("rep", 'b')"#)]
    fn any_other_list_stays_an_in(#[case] condition: &str) {
        let sql = format!("SELECT 1 FROM t WHERE {condition}");
        assert_eq!(render(&sql), Ok(sql));
    }

    #[rstest]
    #[case(
        r#"SELECT bi.* FROM (SELECT bi.rowid AS "RowId", NULL FROM "BaseItems" AS bi ORDER BY bi."Id" LIMIT 20 OFFSET ?) AS page_rowids CROSS JOIN "BaseItems" AS bi ON bi.rowid = page_rowids."RowId""#,
        r#"SELECT bi.* FROM (SELECT "page".*, ROW_NUMBER() OVER () AS "Place" FROM (SELECT bi."FerrofinSeq" AS "RowId", NULL FROM "BaseItems" AS bi ORDER BY bi."Id" NULLS FIRST LIMIT 20 OFFSET $1) AS "page") AS page_rowids JOIN "BaseItems" AS bi ON bi."FerrofinSeq" = page_rowids."RowId" ORDER BY "page_rowids"."Place""#
    )]
    #[case(
        r#"SELECT t.a FROM t WHERE t.b IN (SELECT u."Id" FROM (SELECT a FROM t ORDER BY a LIMIT 1) p CROSS JOIN "BaseItems" AS u ON u.rowid = p.a)"#,
        r#"SELECT t.a FROM t WHERE t.b IN (SELECT u."Id" FROM (SELECT "page".*, ROW_NUMBER() OVER () AS "Place" FROM (SELECT a FROM t ORDER BY a NULLS FIRST LIMIT 1) AS "page") p JOIN "BaseItems" AS u ON u."FerrofinSeq" = p.a ORDER BY "p"."Place")"#
    )]
    // Sorted anyway, or a page in no order, or joined in none.
    #[case(
        "SELECT u.a FROM (SELECT a FROM t ORDER BY a LIMIT 1) p CROSS JOIN u ON u.a = p.a ORDER BY u.b",
        "SELECT u.a FROM (SELECT a FROM t ORDER BY a NULLS FIRST LIMIT 1) p JOIN u ON u.a = p.a ORDER BY u.b NULLS FIRST"
    )]
    #[case(
        "SELECT u.a FROM (SELECT a FROM t LIMIT 1) p CROSS JOIN u ON u.a = p.a",
        "SELECT u.a FROM (SELECT a FROM t LIMIT 1) p JOIN u ON u.a = p.a"
    )]
    #[case(
        "SELECT u.a FROM (SELECT a FROM t ORDER BY a LIMIT 1) p JOIN u ON u.a = p.a",
        "SELECT u.a FROM (SELECT a FROM t ORDER BY a NULLS FIRST LIMIT 1) p JOIN u ON u.a = p.a"
    )]
    fn a_joined_page_keeps_its_order(#[case] sqlite: &str, #[case] postgres: &str) {
        assert_eq!(render(sqlite).as_deref(), Ok(postgres));
    }

    #[rstest]
    #[case("SELECT *", "AS p", "u.rowid = p.a")]
    #[case("SELECT p.*", "AS p", "u.rowid = p.a")]
    #[case("SELECT 1", "", "u.rowid = p.a")]
    #[case("SELECT DISTINCT 1", "p", "u.rowid = p.a")]
    #[case("SELECT COUNT(*)", "p", "u.rowid = p.a")]
    #[case("SELECT a FROM t UNION SELECT 1", "p", "u.rowid = p.a")]
    #[case("SELECT 1", "p", "u.rowid = p.a UNION ALL SELECT a FROM t")]
    #[case("SELECT 1", "p", "u.rowid = p.a GROUP BY p.a")]
    #[case("SELECT 1", "p", "u.rowid = p.a LIMIT 1")]
    // Several rows for one of the page's.
    #[case("SELECT 1", "p", r#"u."ParentId" = p.a"#)]
    #[case("SELECT 1", "p", "u.rowid = p.a OR p.a = 1")]
    #[case("SELECT 1", "p", "u.rowid = p.a CROSS JOIN t")]
    #[case("SELECT 1", "p", "u.rowid > p.a")]
    // One row at most, in a form no statement has.
    #[case("SELECT 1", "p", "p.a = u.rowid")]
    #[case("SELECT 1", "p", "u.rowid = q.a")]
    fn another_form_of_joined_page_is_refused(
        #[case] select: &str,
        #[case] alias: &str,
        #[case] on: &str,
    ) {
        let sql = format!(
            r#"{select} FROM (SELECT a FROM t ORDER BY a LIMIT 1) {alias} CROSS JOIN "BaseItems" AS u ON {on}"#
        );
        assert_eq!(
            render(&sql).expect_err(&sql).cause,
            "a CROSS JOIN that keeps a page's order, in another form than SELECT t.* FROM (…) AS page CROSS JOIN t AS t ON t.rowid = page.c"
        );
    }
}
