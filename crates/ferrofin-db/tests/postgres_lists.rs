//! A list PostgreSQL gets as one array finds the rows SQLite finds with the list as it is
//! written: one bind for each value, or one JSON text. So does one that no array holds,
//! which PostgreSQL gets as SQLite does.
//!
//! Needs the server that `FERROFIN_TEST_DATABASE_URL` names, and returns early without it.

use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use ferrofin_db::test_support::sqlite_test_db;
use ferrofin_db::{Database, sql};
use sql_statements::{record_statements, statements_of};

#[path = "../../ferrofin-core/tests/sql_statements/mod.rs"]
mod sql_statements;

const UPPER: &str = "3F154489-9B02-41F1-2D59-48969679455B";
const LOWER: &str = "3f154489-9b02-41f1-2d59-48969679455b";

/// A text (`{…}` stands for one), and the row's number, which is NULL once.
const ROWS: &str = "('A', 1), ('a', 2), ('1', 3), ('0', 0), ('b', NULL), (NULL, 4), ('', 5), \
     ('{quotes}', 6), ('2.5', 7), ('{UPPER}', 8), ('{LOWER}', 9), ('x\u{FFFD}y', 10), ('xy', 11), \
     ('[1]', 12), ('9223372036854775808', 13), ('-7', 14)";

/// The same table in a database of each kind.
async fn both() -> Option<([Database; 2], TestDatabase)> {
    let server = TestServer::from_env()?;
    let held = server.migrated().await;
    let both = [sqlite_test_db().await, held.open().await];
    let rows = ROWS
        .replace("{quotes}", r#"ä\"''"#)
        .replace("{UPPER}", UPPER)
        .replace("{LOWER}", LOWER);
    for db in &both {
        let table = sql::query("CREATE TABLE lists (a TEXT, n INTEGER)")
            .on_postgres(r#"CREATE TABLE lists (a TEXT COLLATE "C", n BIGINT)"#);
        table.execute(db.writer()).await.expect("a table");
        let rows = format!("INSERT INTO lists (a, n) VALUES {rows}");
        let rows = sql::query(sql::AssertSqlSafe(rows));
        rows.execute(db.writer()).await.expect("rows");
    }
    Some((both, held))
}

/// Has `statement` answer the same on both, order included, and returns the answer.
async fn answer<'q>(
    both: &[Database; 2],
    shown: &str,
    statement: impl Fn() -> sql::QueryScalar<'q, Option<String>>,
) -> Vec<Option<String>> {
    let [sqlite, postgres] = both;
    let expected = statement().fetch_all(sqlite.pool()).await.expect(shown);
    let found = statement().fetch_all(postgres.pool()).await.expect(shown);
    // SQLite keeps a NUL, for which PostgreSQL has U+FFFD.
    let expected: Vec<_> = expected
        .into_iter()
        .map(|text| text.map(|text| text.replace('\0', "\u{FFFD}")))
        .collect();
    assert_eq!(found, expected, "{shown}");
    found
}

/// The ways a statement reads a JSON list, the last three with more of it than its
/// values.
const JSON: [&str; 9] = [
    "SELECT a FROM lists WHERE a IN (SELECT value FROM json_each(?1)) ORDER BY n",
    "SELECT a FROM lists WHERE a NOT IN (SELECT value FROM json_each(?1)) ORDER BY n",
    "SELECT CASE WHEN a IN (SELECT value FROM json_each(?1)) THEN 'in' WHEN NOT (a IN (SELECT value FROM json_each(?1))) THEN 'out' END FROM lists ORDER BY n",
    "SELECT CAST(value AS TEXT) FROM json_each(?1)",
    "SELECT l.a FROM json_each(?1) AS wanted CROSS JOIN lists l ON l.a = CAST(wanted.value AS TEXT) ORDER BY l.n",
    "WITH wanted(x) AS (SELECT value FROM json_each(?1)) SELECT l.a FROM lists l WHERE l.a IN wanted ORDER BY l.n",
    "SELECT CAST(COUNT(*) AS TEXT) FROM json_each(?1) WHERE ?1 IS NOT NULL",
    "SELECT CAST(value AS TEXT) FROM json_each(?1) ORDER BY key",
    "SELECT l.a FROM json_each(?1) wanted JOIN lists l ON l.a = CAST(wanted.value AS TEXT) ORDER BY wanted.key, l.n",
];

#[tokio::test]
async fn a_json_list_is_read_alike() {
    let Some((both, _held)) = both().await else {
        return;
    };
    let many: Vec<String> = (0..3_000).map(|n| format!("x{n}")).collect();
    let many = serde_json::to_string(&[many, vec!["A".to_owned()]].concat()).expect("a list");
    let lists = [
        // How many rows the first statement finds.
        ("[]".to_owned(), 0),
        (r#"["A"]"#.to_owned(), 1),
        (r#"["A", "A", "b", "A"]"#.to_owned(), 2),
        ("[null]".to_owned(), 0),
        (r#"["b", null, "A"]"#.to_owned(), 2),
        (r#"["1", "0", "", "-7"]"#.to_owned(), 4),
        (r#"["ä\\\"'", "e\u0301"]"#.to_owned(), 1),
        (format!(r#"["{UPPER}"]"#), 1),
        (format!(r#"["{LOWER}", "{UPPER}"]"#), 2),
        (many, 1),
        // No array is made of these.
        (r#"{"x": "A", "y": "b"}"#.to_owned(), 2),
        (r#"["A", {"x": 1}]"#.to_owned(), 1),
        (r#"["A", [1]]"#.to_owned(), 2),
    ];
    for sql in JSON {
        for (list, count) in &lists {
            let shown = format!("{sql}\nwith {}", &list[..list.len().min(60)]);
            let found = answer(&both, &shown, || sql::query_scalar(sql).bind(list)).await;
            assert!(
                sql != JSON[0] || found.len() == *count,
                "{shown}\n{found:?}"
            );
        }
        let shown = format!("{sql}\nwith NULL");
        answer(&both, &shown, || {
            sql::query_scalar(sql).bind(None::<String>)
        })
        .await;
    }
    // The first two lists are arrays, the last is not. PostgreSQL reads every value as a
    // text. To SQLite a number is no text and finds none, so only the statements that cast
    // it answer alike.
    for sql in JSON.into_iter().filter(|sql| sql.contains("CAST(")) {
        for list in ["[1, null, 0, -7]", "[true, false]", r#"["A", 2.5]"#] {
            let shown = format!("{sql}\nwith {list}");
            answer(&both, &shown, || sql::query_scalar(sql).bind(list)).await;
        }
    }
}

/// A NUL finds the row stored from it. A bind that is no JSON is refused by both.
#[tokio::test]
async fn a_nul_and_no_json_in_a_list() {
    let Some((both, _held)) = both().await else {
        return;
    };
    for db in &both {
        let insert = sql::query("INSERT INTO lists (a, n) VALUES (?1, 20)").bind("nul\0");
        insert.execute(db.writer()).await.expect("a NUL");
    }
    let found = answer(&both, "a JSON list", || {
        sql::query_scalar(JSON[0]).bind(r#"["nul\u0000", "nul"]"#)
    });
    assert_eq!(found.await, [Some("nul\u{FFFD}".to_owned())]);
    let found = answer(&both, "a list of binds", || {
        let two = sql::query_scalar("SELECT a FROM lists WHERE a IN (?, ?)");
        two.bind("nul\0").bind("nul")
    });
    assert_eq!(found.await, [Some("nul\u{FFFD}".to_owned())]);
    for db in &both {
        let broken = sql::query(JSON[0]).bind("[1").fetch_all(db.pool());
        broken.await.expect_err("no JSON");
    }
}

/// Runs `SELECT a … WHERE column [NOT] IN (list)` between two other binds.
async fn a_bound_list<'q, T: Copy>(both: &[Database; 2], column: &str, list: &[Option<T>])
where
    Option<T>: sql::Bind<'q>,
{
    let places = vec!["?"; list.len()].join(", ");
    for not in ["", "NOT "] {
        let text = format!(
            "SELECT a FROM lists WHERE coalesce(n, 0) <> ? AND {column} {not}IN ({places}) AND coalesce(n, 0) < ? ORDER BY n"
        );
        let shown = format!("{text}, {} values", list.len());
        answer(both, &shown, || {
            let first = sql::query_scalar(sql::AssertSqlSafe(text.clone())).bind(2_i64);
            let all = list.iter().fold(first, |query, value| query.bind(*value));
            all.bind(100_i64)
        })
        .await;
    }
}

#[tokio::test]
async fn a_list_of_binds_is_read_alike() {
    let Some((both, _held)) = both().await else {
        return;
    };
    let long: Vec<String> = (0..3_000).map(|n| format!("x{n}")).collect();
    let long: Vec<_> = ["A"]
        .into_iter()
        .chain(long.iter().map(String::as_str))
        .map(Some)
        .collect();
    let texts: [&[Option<&str>]; 11] = [
        &[],
        &[Some("A")],
        &[Some("A"), Some("A")],
        &[Some("A"), Some("b"), Some("b"), Some("b")],
        &[Some("A"), None],
        &[None, Some("A")],
        &[None, None],
        &[Some(UPPER), Some(LOWER), Some("x")],
        &[Some(r#"ä\"'"#), Some(""), Some("1")],
        &long[..300],
        &long,
    ];
    for list in texts {
        a_bound_list(&both, "a", list).await;
    }
    for list in [
        &[Some(1_i64), Some(2)][..],
        &[Some(1), None],
        &[None, Some(7), Some(7)],
    ] {
        a_bound_list(&both, "n", list).await;
    }
    a_bound_list(&both, "n", &[Some(1_i32), Some(7)]).await;
    // No array of these is made.
    a_bound_list(&both, "n", &[Some(1.0), Some(7.0)]).await;
}

/// Places used twice, lists beside each other, and those that stay as they are.
#[tokio::test]
async fn a_place_can_be_in_a_list_and_beside_it() {
    let Some((both, _held)) = both().await else {
        return;
    };
    for (sql, count) in [
        (
            "SELECT a FROM lists WHERE a IN (?1, ?2) OR a = ?1 ORDER BY n",
            2,
        ),
        (
            "SELECT a FROM lists WHERE a IN (?1, ?2) AND a IN (?2, ?3) ORDER BY n",
            1,
        ),
        (
            "SELECT a FROM lists WHERE a IN (?3, ?1) AND a <> ?2 ORDER BY n",
            2,
        ),
        (
            "SELECT a FROM lists WHERE a IN (?1, ?2) AND a IN (?3, 'b') ORDER BY n",
            1,
        ),
        (
            "SELECT a FROM lists WHERE a COLLATE NOCASE IN (?1, ?2) AND a <> ?3 ORDER BY n",
            2,
        ),
        (
            "SELECT a FROM lists WHERE (a, a) IN (VALUES (?1, ?1), (?2, ?3)) ORDER BY n",
            1,
        ),
        (
            "SELECT a FROM lists WHERE a IN (SELECT value FROM json_each(json_array(?1, ?2))) AND a <> ?3 ORDER BY n",
            2,
        ),
    ] {
        let found = answer(&both, sql, || {
            sql::query_scalar(sql).bind("A").bind("b").bind("a")
        });
        assert_eq!(found.await.len(), count, "{sql}");
    }
}

/// A long list is read in blocks, each as long as its own database takes
/// ([`list_max`](sql::Backend::list_max)), also with one of each open.
#[tokio::test]
async fn a_long_list_is_read_in_blocks() {
    let Some((both, _held)) = both().await else {
        return;
    };
    record_statements();
    let ids: Vec<String> = (0..2_049).map(|n| format!("id {n:04}")).collect();
    // The first and the last of a block of either.
    let stored = [0, 255, 256, 2_047, 2_048].map(|n: usize| ids[n].clone());
    for db in &both {
        for id in &stored {
            let insert = sql::query(
                r#"INSERT INTO "BaseItems" ("Id", "IsFolder", "IsInMixedFolder", "IsLocked",
                       "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem", "Type", "Data")
                   VALUES (?1, 0, 0, 0, 0, 0, 0, 0, 'Movie', '{}')"#,
            );
            insert.bind(id).execute(db.writer()).await.expect("an item");
        }
    }
    for (length, blocks) in [
        (256, [1, 1]),
        (257, [2, 1]),
        (2_048, [8, 1]),
        (2_049, [9, 2]),
    ] {
        for (db, blocks) in both.iter().zip(blocks) {
            let (rows, statements) = statements_of(db.item_data_blobs(&ids[..length])).await;
            let mut found: Vec<_> = rows.expect("rows").into_iter().map(|(id, _)| id).collect();
            found.sort_unstable();
            let wanted = stored.iter().filter(|id| ids[..length].contains(id));
            assert!(found.iter().eq(wanted), "{length} ids: {found:?}");
            assert_eq!(
                statements.len(),
                blocks,
                "{length} ids on {:?}",
                db.backend()
            );
        }
    }
}
