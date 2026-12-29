//! The same statement on SQLite, as it is written, and on PostgreSQL, as
//! [`render`] writes it: they answer the same, over rows with NULLs, mixed case,
//! letters beyond ASCII, backslashes, `%` and `_`, in a PostgreSQL database that
//! sorts by a language's rules and not by the bytes.
//!
//! Needs the server that `FERROFIN_TEST_DATABASE_URL` names
//! ([`TestServer`]), and returns early without it.

use ferrofin_db::sql::render;
use ferrofin_db::test_support::postgres::TestServer;
use sqlx::postgres::PgConnection;
use sqlx::sqlite::SqliteConnection;
use sqlx::{AssertSqlSafe, Connection as _, Row as _, TypeInfo as _, ValueRef as _};

/// Statements that read. One with no `ORDER BY` at its end may answer in any
/// order.
const READS: &[&str] = &[
    "SELECT id, a IS b, a IS NOT b, n IS m, n IS NOT m FROM t",
    "SELECT id FROM t WHERE a IS b OR n IS 1",
    "SELECT id FROM t WHERE a IS NOT 'abc' AND n IS NOT NULL",
    "SELECT id, a IN (), a NOT IN (), n IN (), NULL IN (), NULL NOT IN () FROM t",
    "SELECT id FROM t WHERE a COLLATE NOCASE NOT IN () AND NOT n IN ()",
    "WITH page(x) AS (SELECT b FROM t WHERE n = 1) SELECT id FROM t WHERE +a IN page",
    "WITH page(x) AS (SELECT b FROM t WHERE b IS NOT NULL AND n = 1 AND m = 0) SELECT id FROM t WHERE a NOT IN page",
    "SELECT id, substr(a, 1, n) FROM t WHERE n >= 0",
    "SELECT id, substr(a, 2, length(b)) FROM t",
    "SELECT id FROM t WHERE a LIKE b",
    "SELECT id, +a LIKE b, NOT (+a LIKE b) FROM t WHERE +a LIKE b OR +lower(b) LIKE '%c%' OR b IS NULL",
    // Texts no column is part of sort and fold by the database's collation.
    "SELECT 'Ä' LIKE 'ä', 'K' LIKE '\u{212a}', 'aB' LIKE 'Ab', 'Ä' NOT LIKE 'ä'",
    "SELECT lower('ÄB\u{212a}İ'), upper('äbı'), 'Ä' = 'ä' COLLATE NOCASE, 'aB' = 'Ab' COLLATE NOCASE",
    "SELECT id FROM t WHERE a NOT LIKE b",
    r"SELECT id, a LIKE 'a%', a LIKE '%\%', a LIKE 'a_c', a LIKE '%K%', a LIKE 'ä%', a LIKE '' FROM t",
    r"SELECT id FROM t WHERE a LIKE '%\%%' ESCAPE '\'",
    "SELECT id FROM t WHERE a LIKE '%!_%' ESCAPE '!' OR b NOT LIKE '%c' ESCAPE '!'",
    "SELECT id FROM t WHERE a || b LIKE '%cA%'",
    "SELECT id FROM t WHERE lower(a) LIKE lower(b) || '%'",
    "SELECT id FROM t WHERE a COLLATE NOCASE = b",
    "SELECT id FROM t WHERE a = b COLLATE NOCASE",
    "SELECT id FROM t WHERE a <> b COLLATE NOCASE",
    "SELECT id FROM t WHERE a COLLATE NOCASE < b",
    "SELECT id FROM t WHERE a COLLATE NOCASE >= b",
    "SELECT id FROM t WHERE a COLLATE NOCASE IN ('ABC', 'äbc', 'k', NULL)",
    "SELECT id FROM t WHERE a COLLATE NOCASE NOT IN ('ABC', 'äbc')",
    "SELECT id FROM t WHERE a COLLATE NOCASE IN (SELECT upper(b) FROM t WHERE n = 1)",
    "SELECT COUNT(DISTINCT a COLLATE NOCASE), COUNT(DISTINCT a), COUNT(a), COUNT(*) FROM t",
    "SELECT id FROM t ORDER BY a COLLATE NOCASE, b COLLATE NOCASE DESC, id",
    "SELECT id, lower(a), upper(a), length(a), lower(a || b) FROM t",
    "SELECT id FROM t ORDER BY a, b DESC, n, id",
    "SELECT id FROM t ORDER BY a DESC, b, n DESC, id",
    "SELECT id FROM t ORDER BY a IS NULL, lower(a), n DESC, id DESC",
    "SELECT id FROM t ORDER BY CASE WHEN n = 1 THEN a ELSE b END, id",
    "SELECT id FROM t ORDER BY coalesce(a, b, 'x') DESC, id",
    "SELECT id FROM t ORDER BY n, id LIMIT 7 OFFSET 3",
    "SELECT id FROM t ORDER BY n DESC, id LIMIT -1 OFFSET 400",
    "SELECT id FROM t WHERE a < b",
    "SELECT id FROM t WHERE a BETWEEN 'A' AND 'a' AND 1",
    "SELECT id FROM t WHERE a || '' > 'B' || ''",
    "SELECT id, max(n, m), min(n, m), max(n, 1), min(n, m, 0) FROM t",
    "SELECT id, max(a, b), min(a, b) FROM t",
    "SELECT id, max(coalesce(n, 0), coalesce(m, 0)) FROM t",
    "SELECT max(a), min(a), max(n), min(n), sum(n), count(n) FROM t",
    "SELECT n, max(a), min(b), sum(m), count(*) FROM t GROUP BY n",
    "SELECT n, sum(m) FROM t GROUP BY n HAVING count(*) > 1 AND sum(m) IS NOT NULL",
    "SELECT n, group_concat(a) FROM (SELECT DISTINCT n, a FROM t ORDER BY n, a) GROUP BY n",
    "SELECT id, row_number() OVER (PARTITION BY n ORDER BY a DESC, id) FROM t",
    "SELECT id, row_number() OVER (ORDER BY a COLLATE NOCASE, id) FROM t",
    "SELECT id, substr(a, 1, 2), substr(a, 2), substr(a, length(b) + 1) FROM t",
    "SELECT id, instr(a, b), instr(a, ''), instr(a, 'c') FROM t",
    "SELECT id, nullif(a, b), coalesce(a, b, ''), abs(n), a || b FROM t",
    "SELECT id, CAST(n AS TEXT), CAST(a AS TEXT) FROM t",
    "SELECT id, n + m, n - m, n * m, -n, n + 1 * 2 FROM t",
    "SELECT id FROM t WHERE NOT (a = b) OR n = 1 AND m = 0",
    "SELECT id FROM t WHERE (n = 1) = (m = 1)",
    "SELECT id FROM t WHERE (a = b) IS (n = m)",
    "SELECT id FROM t WHERE (n, m) IN (VALUES (1, 0), (0, 1))",
    "SELECT id FROM t WHERE (a, b) IS NOT (b, a)",
    "SELECT id FROM t WHERE a IN (SELECT b FROM t WHERE n IS 1)",
    "SELECT id FROM t WHERE a NOT IN (SELECT b FROM t WHERE b IS NOT NULL AND n = 1 AND m = 0)",
    "SELECT id FROM t WHERE +n = 1 AND +a = b",
    "SELECT DISTINCT a FROM t ORDER BY a DESC",
    "SELECT a FROM t UNION SELECT b FROM t ORDER BY 1 DESC",
    "SELECT a, n FROM t WHERE n = 1 UNION ALL SELECT b, m FROM t WHERE m = 1",
    r#"SELECT id, "Played" = 1, "Played" IS NOT 1, "Likes" = 0, "Likes" IS 0, "Likes" IS NOT 1, "Likes" IS NULL FROM "UserData""#,
    r#"SELECT id FROM "UserData" WHERE "Played" = 1 AND "Likes" IS NOT 1"#,
    r#"SELECT id FROM "UserData" WHERE "Played""#,
    r#"SELECT id FROM "UserData" WHERE NOT "Played" OR "Likes""#,
    r#"SELECT id FROM "UserData" WHERE coalesce("Likes", 0) = 0"#,
    r#"SELECT id FROM "UserData" WHERE coalesce("Likes", 1) = "Played""#,
    r#"SELECT id FROM "UserData" WHERE "Likes" <> 1 OR 0 <> "Played""#,
    r#"SELECT id FROM "UserData" WHERE "Likes" IN (0, 1) AND "Played" NOT IN (1)"#,
    r#"SELECT id FROM "UserData" WHERE "Likes" IS "Played""#,
    r#"SELECT id, CASE WHEN "Likes" THEN 1 ELSE 0 END, CASE WHEN "Played" = 1 THEN "Likes" ELSE 0 END FROM "UserData""#,
    r#"SELECT id, CAST("Likes" AS TEXT), CAST("Played" AS TEXT) || 'x' FROM "UserData""#,
    r#"SELECT id FROM "UserData" ORDER BY "Likes", "Played" DESC, id"#,
    r#"SELECT id FROM "UserData" ORDER BY "Likes" DESC, "Played" = 1, id"#,
    r#"SELECT sum(CASE WHEN "Played" = 1 THEN 1 ELSE 0 END), sum(CASE WHEN "Likes" IS 0 THEN n ELSE 0 END) FROM "UserData""#,
    r#"SELECT id FROM "UserData" u WHERE EXISTS (SELECT 1 FROM "UserData" x WHERE x."Played" = 0 AND x.n = u.n)"#,
    r#"SELECT id, EXISTS (SELECT 1 FROM "UserData" x WHERE x.n > u.n) = "Played" FROM "UserData" u"#,
    r#"SELECT id FROM "UserData" WHERE (SELECT max(CASE WHEN "Played" THEN 1 ELSE 0 END) FROM "UserData") = n"#,
    r#"SELECT "Id" FROM "BaseItems" ORDER BY "SortName""#,
    r#"SELECT "Id" FROM "BaseItems" ORDER BY "SortName" DESC LIMIT 4 OFFSET 2"#,
    r#"SELECT "Id" FROM "BaseItems" ORDER BY rowid DESC"#,
    r#"SELECT "Id" FROM "BaseItems" WHERE rowid > 3 ORDER BY rowid"#,
    r#"SELECT x."Id" FROM (SELECT bi.* FROM "BaseItems" bi WHERE bi."IsFolder" = 0) x ORDER BY x."SortName""#,
    r#"SELECT bi."Id", t.id FROM "BaseItems" bi CROSS JOIN t ON t.id = bi."Id" ORDER BY bi."SortName""#,
    r#"SELECT bi."Id" FROM "BaseItems" bi CROSS JOIN "UserData" u WHERE u.id = bi."Id" ORDER BY bi."IsFolder""#,
    r#"SELECT value FROM json_each('["b","A","a","Ä",null,"B"]') ORDER BY CAST(value AS TEXT)"#,
    r#"SELECT min(CAST(value AS TEXT)), max(CAST(value AS TEXT)) FROM json_each('["b","A","a","Ä","B"]')"#,
    r#"SELECT key, value FROM json_each('{"b":"x","A":"y","a":"z"}') ORDER BY key"#,
    r#"SELECT json_object('a', a, 'n', n, 'j', json('[1, "x"]')) FROM t"#,
    "SELECT json_array(a, n, NULL, 'x') FROM t",
    "SELECT json_group_array(value) FROM (SELECT DISTINCT a AS value FROM t WHERE a IS NOT NULL ORDER BY a)",
    r#"SELECT "Data" -> '$.a', json_extract("Data", '$.s'), json_type("Data", '$.a') FROM "BaseItems" WHERE "Data" LIKE '{%'"#,
    r#"SELECT "Id" FROM "BaseItems" WHERE json_valid("Data") = 1 AND CASE WHEN json_valid("Data") THEN json_extract("Data", '$.s') END IS NOT 'x'"#,
    r#"SELECT json_patch('{"a":1,"b":2}', json_object('b', NULL, 'c', a)) FROM t"#,
    r#"SELECT json_set('{"a":1}', '$.b', a), json_set('{"a":1}', '$.b', n) FROM t"#,
    r#"SELECT id, max("Likes", "Played"), min("Played", "Likes") FROM "UserData""#,
    r#"SELECT key IS NOT NULL, value FROM json_each('["b","A",null,"a",1,2.5,true,false,"Ä"]') ORDER BY key"#,
    r#"SELECT CAST(value AS BIGINT) + 1 FROM json_each('[3, null, -4, "5"]') ORDER BY key"#,
    r#"SELECT "Id" FROM "BaseItems" ORDER BY +"SortName" COLLATE NOCASE, "Id" LIMIT -1"#,
    r#"SELECT json_patch('{"VideoType":1,"b":2}', json_object('VideoType', json(value -> '$.v'))) FROM json_each('[{"v":3},{"v":"Dvd"},{"v":null},{"v":true},{"v":false},{"v":2.5},{"v":{"x":[1]}},{}]') ORDER BY key"#,
    r"SELECT a FROM t WHERE a LIKE '%\' OR b LIKE '\%' ORDER BY id",
    r#"SELECT CAST("Likes" AS BIGINT), CAST("Played" AS INTEGER) + 1 FROM "UserData" ORDER BY id"#,
];

/// Statements that write `"UserData"`, whose rows are compared afterwards.
const WRITES: &[&str] = &[
    r#"INSERT INTO "UserData" (id, "Played", "Likes", n) VALUES (100, 1, 0, 1), (101, 0, NULL, 0)"#,
    r#"INSERT INTO "UserData" (id, "Played", "Likes", n) SELECT 102, 1, CASE WHEN n = 1 THEN 1 ELSE 0 END, 1 FROM "UserData" WHERE id = 1"#,
    r#"INSERT OR IGNORE INTO "UserData" (id, "Played", n) VALUES (1, 0, 9), (103, 1, 9)"#,
    r#"INSERT INTO "UserData" (id, "Played", n) VALUES (1, 0, 9) ON CONFLICT(id) DO UPDATE SET "Played" = excluded."Played", n = "UserData".n + 1 WHERE "UserData"."Played" IS NOT excluded."Played""#,
    r#"INSERT INTO "UserData" (id, "Played", n) VALUES (1, 0, 9), (4, 0, 9), (5, 0, 9) ON CONFLICT(id) DO UPDATE SET "Played" = "Likes" IS NOT 1, n = n + excluded.n WHERE n IS NOT NULL OR "Likes" = 1"#,
    r#"UPDATE "UserData" SET "Likes" = 1, "Played" = 0, n = 0 WHERE id < 3"#,
    r#"UPDATE "UserData" SET "Likes" = n = 1, "Played" = coalesce("Likes", 0) WHERE id > 2"#,
    r#"DELETE FROM "UserData" WHERE "Likes" IS 0 OR n = 0"#,
];

const TEXTS: &[Option<&str>] = &[
    None,
    Some(""),
    Some("abc"),
    Some("ABC"),
    Some("Äbc"),
    Some("äBC"),
    Some("a%c"),
    Some("a_c"),
    Some(r"a\c"),
    Some(r"\"),
    Some("50%"),
    Some("straße"),
    Some("STRASSE"),
    // Letters whose other case is of another length or alphabet.
    Some("ı"),
    Some("İ"),
    Some("\u{212a}"),
    Some("k"),
    Some("B"),
    Some("é"),
    Some("É"),
    Some("Zz"),
    Some("zz"),
];

/// The tables with their rows, in a text both databases take but for the types.
fn setup(text: &str, boolean: &str, number: &str) -> String {
    let literal = |text: Option<&str>| {
        text.map_or_else(
            || "NULL".to_owned(),
            |text| format!("'{}'", text.replace('\'', "''")),
        )
    };
    let numbers = ["NULL", "0", "1", "-1", "2"];
    let pairs = TEXTS
        .iter()
        .flat_map(|&a| TEXTS.iter().map(move |&b| (literal(a), literal(b))));
    let rows: Vec<String> = pairs
        .enumerate()
        .map(|(id, (a, b))| {
            let count = numbers.len();
            let (n, m) = (numbers[id % count], numbers[id / count % count]);
            format!("({id}, {a}, {b}, {n}, {m})")
        })
        .collect();
    format!(
        r#"
        CREATE TEMP TABLE t (id {number} PRIMARY KEY, a {text}, b {text}, n BIGINT, m BIGINT);
        INSERT INTO t VALUES {};
        CREATE TEMP TABLE "UserData" (
            id {number} PRIMARY KEY, "Played" {boolean} NOT NULL, "Likes" {boolean}, n BIGINT);
        INSERT INTO "UserData" VALUES
            (1, TRUE, TRUE, 1), (2, TRUE, FALSE, 0), (3, FALSE, NULL, 1),
            (4, FALSE, TRUE, NULL), (5, TRUE, NULL, 2), (6, FALSE, FALSE, 1);
        CREATE TEMP TABLE "BaseItems" ("Id" {number}, "SortName" {text}, "IsFolder" {boolean}, "Data" {text});
        "#,
        rows.join(", ")
    )
}

/// Rows whose insertion order is not that of any column.
const ITEMS: &str = r#"
    INSERT INTO "BaseItems" ("Id", "SortName", "IsFolder", "Data") VALUES
        (9, 'b', TRUE, '{"a":1,"s":"x"}'), (3, 'a', FALSE, '{"a":"q","s":"y"}'),
        (7, 'b', FALSE, '{"a":null}'), (1, NULL, TRUE, NULL), (5, 'B', FALSE, '{"s":true}'),
        (2, 'b', TRUE, 'nope'), (8, NULL, FALSE, '{"a":[1, 2]}');
"#;

/// Every value as SQLite writes it: a boolean is `1` or `0`.
type Rows = Vec<Vec<Option<String>>>;

async fn on_sqlite(connection: &mut SqliteConnection, sql: &str) -> Result<Rows, sqlx::Error> {
    let rows = sqlx::raw_sql(AssertSqlSafe(sql))
        .fetch_all(connection)
        .await?;
    rows.iter()
        .map(|row| (0..row.len()).map(|at| row.try_get_unchecked(at)).collect())
        .collect()
}

async fn on_postgres(connection: &mut PgConnection, sql: &str) -> Result<Rows, sqlx::Error> {
    // Not prepared, so that every value comes as text.
    let rows = sqlx::raw_sql(AssertSqlSafe(sql))
        .fetch_all(connection)
        .await?;
    let read = |row: &sqlx::postgres::PgRow, at: usize| {
        let value = row.try_get_raw(at)?;
        if value.is_null() {
            return Ok(None);
        }
        let is_boolean = value.type_info().name() == "BOOL";
        let text = value.as_str().map_err(sqlx::Error::Decode)?;
        Ok(Some(if is_boolean {
            u8::from(text == "t").to_string()
        } else {
            text.to_owned()
        }))
    };
    rows.iter()
        .map(|row| (0..row.len()).map(|at| read(row, at)).collect())
        .collect()
}

/// Whether `sql` has an `ORDER BY` outside every parenthesis.
fn is_ordered(sql: &str) -> bool {
    let mut depth = 0;
    let outside = sql.chars().filter(|&c| {
        depth += i32::from(c == '(') - i32::from(c == ')');
        depth == 0
    });
    outside.collect::<String>().contains("ORDER BY")
}

#[tokio::test]
async fn both_databases_answer_the_same() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let pools = database.connect().await;
    let mut postgres = pools.write.acquire().await.expect("a connection");
    let text = "TEXT COLLATE \"C\"";
    let tables = setup(text, "BOOLEAN", "BIGINT")
        + r#"ALTER TABLE pg_temp."BaseItems"
             ADD COLUMN "FerrofinSeq" BIGINT GENERATED BY DEFAULT AS IDENTITY;"#
        + ITEMS;
    on_postgres(&mut postgres, &tables).await.expect("tables");
    let mut sqlite = SqliteConnection::connect("sqlite::memory:")
        .await
        .expect("SQLite");
    let tables = setup("TEXT", "INTEGER", "INTEGER") + ITEMS;
    on_sqlite(&mut sqlite, &tables).await.expect("tables");
    let folds = "SELECT 'B' < 'a'";
    let by_language = on_postgres(&mut postgres, folds).await.expect("compare");
    assert_eq!(
        by_language[0][0].as_deref(),
        Some("0"),
        "a database that sorts by the bytes"
    );

    let mut differ = Vec::new();
    let writes = WRITES.iter().map(|&sql| (sql, true));
    for (sql, writes) in READS.iter().map(|&sql| (sql, false)).chain(writes) {
        let rendered = match render(sql) {
            Ok(rendered) => rendered,
            Err(error) => {
                differ.push(error.to_string());
                continue;
            }
        };
        let around = |sql: &str| {
            if writes {
                format!(r#"BEGIN; {sql}; SELECT * FROM "UserData"; ROLLBACK"#)
            } else {
                sql.to_owned()
            }
        };
        let expected = on_sqlite(&mut sqlite, &around(sql)).await;
        let mut expected = expected.unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert!(!expected.is_empty(), "{sql}: no rows to compare");
        let answer = on_postgres(&mut postgres, &around(&rendered)).await;
        let mut answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                differ.push(format!("{rendered}: {error}"));
                let _ = on_postgres(&mut postgres, "ROLLBACK").await;
                continue;
            }
        };
        if writes || !is_ordered(sql) {
            expected.sort();
            answer.sort();
        }
        if let Some(at) =
            (0..expected.len().max(answer.len())).find(|&at| expected.get(at) != answer.get(at))
        {
            differ.push(format!(
                "{sql}\n    SQLite: {:?}\n    PostgreSQL: {:?}\n    {rendered}",
                expected.get(at),
                answer.get(at)
            ));
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// The columns the renderer knows by name are what the schema says: those that
/// are booleans, fractions or whole numbers, and the tables whose rows have the
/// number that stands for `rowid`.
#[tokio::test]
async fn the_renderer_knows_the_columns_of_the_schema() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let pools = database.connect().await;
    let columns: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text, data_type::text
         FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name <> '_sqlx_migrations'",
    )
    .fetch_all(&pools.read)
    .await
    .expect("the columns");
    assert!(!columns.is_empty(), "the schema has no tables");

    let renders = |sql: String| render(&sql).ok();
    let of_type = |name: &str, kind: &str| {
        columns
            .iter()
            .any(|(_, column, found)| column == name && found == kind)
    };
    let mut wrong = Vec::new();
    for (table, column, kind) in &columns {
        let compared = renders(format!(r#"SELECT 1 FROM "{table}" WHERE "{column}" = 1"#));
        if compared.is_some_and(|sql| sql.ends_with("TRUE")) != (kind == "boolean") {
            wrong.push(format!(
                "{table}.{column}: {kind}, BOOLEAN_COLUMNS says another"
            ));
        }
        let as_text = renders(format!(r#"SELECT CAST("{column}" AS TEXT) FROM "{table}""#));
        if as_text.is_none() != of_type(column, "double precision") {
            wrong.push(format!("{table}.{column}: {kind}, FRACTIONS says another"));
        }
        let as_number = renders(format!(
            r#"SELECT CAST("{column}" AS BIGINT) FROM "{table}""#
        ));
        if as_number.is_some() && !["boolean", "integer", "bigint"].contains(&kind.as_str()) {
            wrong.push(format!(
                "{table}.{column}: {kind}, WHOLE_NUMBERS says another"
            ));
        }
        let numbered = columns
            .iter()
            .any(|(of, column, _)| of == table && column == "FerrofinSeq");
        if renders(format!(r#"SELECT rowid FROM "{table}""#)).is_some() != numbered {
            wrong.push(format!("{table}: SEQUENCED_TABLES does not agree"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A name compared without regard to case is looked up in the index made for it.
#[tokio::test]
async fn a_folded_name_uses_its_index() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let pools = database.connect().await;
    let sql = r#"SELECT "Id" FROM "Peoples" WHERE "Name" = 'x' COLLATE NOCASE"#;
    let rendered = render(sql).expect("rendered");
    let mut connection = pools.read.acquire().await.expect("a connection");
    // The table is empty, and reading all of it cheaper.
    let sql = format!("SET enable_seqscan = off; EXPLAIN {rendered}");
    let plan = on_postgres(&mut connection, &sql).await.expect("a plan");
    let plan: Vec<String> = plan.into_iter().flatten().flatten().collect();
    assert!(
        plan.iter().any(|line| line.contains("Index Cond")),
        "{plan:#?}"
    );
}
