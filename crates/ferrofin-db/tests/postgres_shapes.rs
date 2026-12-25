//! The queries that PostgreSQL's text turns around find SQLite's rows: a recursive
//! query with several parts that read it, the columns beside a `MIN`, a page of
//! groups, and a page that gives a join its order. A path of any length is found by
//! its index.

use std::fmt::Write as _;

use ferrofin_db::postgres::PostgresPools;
use ferrofin_db::sql::render;
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use ferrofin_db::test_support::sqlite_test_db;
use sqlx::{AssertSqlSafe, Row as _, SqlitePool};

/// The same rows on SQLite and on PostgreSQL.
struct Both {
    sqlite: SqlitePool,
    postgres: PostgresPools,
    _database: TestDatabase,
}

impl Both {
    /// `None` when there is no PostgreSQL server to test on.
    async fn open() -> Option<Self> {
        let database = TestServer::from_env()?.migrated().await;
        let sqlite = sqlite_test_db().await;
        Some(Self {
            sqlite: sqlite.sqlite_pool().expect("SQLite").clone(),
            postgres: database.connect().await,
            _database: database,
        })
    }

    /// Runs a write on both, which has to touch as many rows.
    async fn write(&self, sql: &str, args: &[&str]) {
        let rendered = render(sql).expect("renders");
        let mut sqlite = sqlx::query(AssertSqlSafe(sql));
        let mut postgres = sqlx::query(AssertSqlSafe(rendered.as_str()));
        for arg in args {
            sqlite = sqlite.bind(*arg);
            postgres = postgres.bind(*arg);
        }
        let expected = sqlite.execute(&self.sqlite).await.expect("SQLite");
        let written = postgres.execute(&self.postgres.write).await.expect(sql);
        assert_eq!(
            written.rows_affected(),
            expected.rows_affected(),
            "{sql} {args:?}"
        );
    }

    /// The `"Id"` of each row, in order, which has to be the same on both.
    async fn ids(&self, sql: &str, args: &[&str]) -> Vec<String> {
        let rendered = render(sql).expect("renders");
        let mut sqlite = sqlx::query(AssertSqlSafe(sql));
        let mut postgres = sqlx::query(AssertSqlSafe(rendered.as_str()));
        for arg in args {
            sqlite = sqlite.bind(*arg);
            postgres = postgres.bind(*arg);
        }
        let expected = sqlite.fetch_all(&self.sqlite).await.expect("SQLite");
        let expected: Vec<String> = expected.iter().map(|row| row.get("Id")).collect();
        let found = postgres.fetch_all(&self.postgres.read).await.expect(sql);
        let found: Vec<String> = found.iter().map(|row| row.get("Id")).collect();
        assert_eq!(found, expected, "{sql} {args:?}");
        found
    }

    /// Adds items: each one's id, sort name, presentation key, parent and primary
    /// version, as SQL.
    async fn add_items(&self, of_type: &str, items: &[[String; 5]]) {
        for items in items.chunks(1_000) {
            let mut sql = String::from(
                r#"INSERT INTO "BaseItems" ("Id", "SortName", "PresentationUniqueKey", "ParentId", "PrimaryVersionId", "Type",
                   "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem") VALUES "#,
            );
            for (at, item) in items.iter().enumerate() {
                let comma = if at == 0 { "" } else { ", " };
                write!(
                    sql,
                    "{comma}({}, '{of_type}', 0, 0, 0, 0, 0, 0, 0)",
                    item.join(", ")
                )
                .expect("a String");
            }
            self.write(&sql, &[]).await;
        }
    }
}

/// Numbers that look random and are the same in every run.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 33).expect("31 bits") % end
    }

    fn one_of<'a>(&mut self, values: &[&'a str]) -> &'a str {
        values[self.below(values.len())]
    }
}

/// How many items a graph has.
const ITEMS: usize = 14;

fn id(graph: usize, item: usize) -> String {
    format!("G{graph:02}-{item:02}")
}

/// Items with any parents, links, ancestors and versions, circles among them.
async fn add_graph(both: &Both, graph: usize, numbers: &mut Numbers) {
    let mut items = Vec::new();
    for item in 0..ITEMS {
        let mut other = |one_in: usize| {
            if numbers.below(one_in) == 0 {
                "NULL".to_owned()
            } else {
                format!("'{}'", id(graph, numbers.below(ITEMS)))
            }
        };
        let (parent, mut primary) = (other(5), other(2));
        // Most items are no version of another.
        if numbers.below(2) == 0 {
            "NULL".clone_into(&mut primary);
        }
        items.push([
            format!("'{}'", id(graph, item)),
            numbers
                .one_of(&["'a'", "'b'", "'B'", "'é'", "NULL"])
                .to_owned(),
            numbers
                .one_of(&["'k'", "'K'", "'l'", "'m'", "NULL"])
                .to_owned(),
            parent,
            primary,
        ]);
    }
    both.add_items(&format!("graph {graph}"), &items).await;
    for order in 0..4 + numbers.below(10) {
        let (parent, child) = (numbers.below(ITEMS), numbers.below(ITEMS));
        both.write(
            &format!(
                r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType") VALUES (?1, {order}, ?2, {})"#,
                numbers.below(4)
            ),
            &[&id(graph, parent), &id(graph, child)],
        )
        .await;
    }
    for _ in 0..8 {
        let (item, parent) = (numbers.below(ITEMS), numbers.below(ITEMS));
        both.write(
            r#"INSERT OR IGNORE INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?1, ?2)"#,
            &[&id(graph, item), &id(graph, parent)],
        )
        .await;
    }
}

/// The parents an item is linked under, and theirs, as `HasSubtitles` and its like
/// find them (`translate_query.rs`).
const LINK_PARENTS: &str = r#"WITH RECURSIVE link_parents("Id") AS (
        SELECT lc."ParentId" FROM "LinkedChildren" lc WHERE lc."ChildType" NOT IN (2, 3) AND lc."ChildId" = ?1
        UNION
        SELECT lc."ParentId" FROM link_parents f
        JOIN "LinkedChildren" lc ON lc."ChildId" = f."Id" WHERE lc."ChildType" NOT IN (2, 3)
        UNION
        SELECT lc."ParentId" FROM link_parents f
        JOIN "AncestorIds" a ON a."ItemId" = f."Id"
        JOIN "LinkedChildren" lc ON lc."ChildId" = a."ParentItemId" WHERE lc."ChildType" NOT IN (2, 3)
    ) SELECT "Id" FROM link_parents ORDER BY "Id""#;

/// The items above one, the nearest first (`item_repository.rs`).
const CHAIN: &str = r#"WITH RECURSIVE chain(id, depth) AS (
        SELECT ?1, 0
        UNION ALL
        SELECT bi."ParentId", c.depth + 1 FROM chain c JOIN "BaseItems" bi ON bi."Id" = c.id
        WHERE bi."ParentId" IS NOT NULL AND c.depth < 20
    ) SELECT bi.* FROM chain c JOIN "BaseItems" bi ON bi."Id" = c.id
      WHERE c.depth > 0 ORDER BY c.depth ASC"#;

/// Stores that chain (`library_structure_repository.rs`).
const STORE_CHAIN: &str = r#"WITH RECURSIVE "chain"("ParentItemId") AS (
        SELECT ?2
        UNION
        SELECT p."ParentId" FROM "chain" c JOIN "BaseItems" p ON p."Id" = c."ParentItemId"
        WHERE p."ParentId" IS NOT NULL)
    INSERT OR IGNORE INTO "AncestorIds" ("ItemId", "ParentItemId")
    SELECT ?1, "ParentItemId" FROM "chain" WHERE "ParentItemId" IN (SELECT "Id" FROM "BaseItems")"#;

/// One movie of each version group, the primary before its versions
/// (`translate_query.rs`).
const MOVIE_REPS: &str = r#"WITH movie_reps AS MATERIALIZED (
        SELECT bi."Id", bi."SortName",
            MIN(CASE WHEN bi."PrimaryVersionId" IS NULL THEN '0' ELSE '1' END || bi."Id")
        FROM "BaseItems" AS bi WHERE bi."Type" = ?1 GROUP BY bi."PresentationUniqueKey"
    ) SELECT "Id" FROM movie_reps ORDER BY "SortName", "Id""#;

#[tokio::test]
async fn recursive_queries_and_groups_find_the_same_rows() {
    let Some(both) = Both::open().await else {
        return;
    };
    let mut numbers = Numbers(0x2281);
    let (mut linked, mut above, mut groups) = (0, 0, 0);
    for graph in 0..20 {
        add_graph(&both, graph, &mut numbers).await;
        groups += both
            .ids(MOVIE_REPS, &[&format!("graph {graph}")])
            .await
            .len();
        for item in 0..ITEMS {
            let item = id(graph, item);
            linked += both.ids(LINK_PARENTS, &[&item]).await.len();
            above += both.ids(CHAIN, &[&item]).await.len();
        }
        for item in 0..ITEMS {
            let parent = id(graph, numbers.below(ITEMS));
            both.write(STORE_CHAIN, &[&id(graph, item), &parent]).await;
        }
    }
    let stored = both
        .ids(
            r#"SELECT "ItemId" || "ParentItemId" AS "Id" FROM "AncestorIds" ORDER BY "ItemId", "ParentItemId""#,
            &[],
        )
        .await;
    // Not of nothing.
    assert!(
        linked > 100 && above > 100 && groups > 60 && stored.len() > 300,
        "{linked} {above} {groups} {}",
        stored.len()
    );
}

/// The page of the items that stand for their groups (`translate_query.rs`,
/// `push_group_head`), and the same page with its total.
const GROUPS_PAGES: [&str; 2] = [
    r#"SELECT bi.* FROM "BaseItems" AS bi WHERE bi."Id" IN (SELECT "rep" FROM (
        SELECT COALESCE(MIN(CASE WHEN bi."PrimaryVersionId" IS NULL THEN bi."Id" END), MIN(bi."Id")) AS "rep"
        FROM "BaseItems" AS bi WHERE bi."Type" = 'grouped' GROUP BY bi."PresentationUniqueKey"))
    ORDER BY bi."SortName", bi."Id" LIMIT 20"#,
    r#"WITH page_reps AS MATERIALIZED (
        SELECT COALESCE(MIN(CASE WHEN bi."PrimaryVersionId" IS NULL THEN bi."Id" END), MIN(bi."Id")) AS "rep"
        FROM "BaseItems" AS bi WHERE bi."Type" = 'grouped' GROUP BY bi."PresentationUniqueKey")
    SELECT bi.*, (SELECT COUNT(*) FROM page_reps) AS "Total" FROM "BaseItems" AS bi
    WHERE bi."Id" IN (SELECT "rep" FROM page_reps) ORDER BY bi."SortName", bi."Id" LIMIT 20"#,
];

/// Whether PostgreSQL has statistics of the items.
async fn has_statistics(tx: &mut sqlx::PgConnection) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stats WHERE tablename = 'BaseItems')")
        .fetch_one(tx)
        .await
        .expect("statistics")
}

/// A page of groups finds its items by their ids, with statistics of the table or
/// without: it does not read all others to look each up among the groups.
#[tokio::test]
async fn a_page_of_groups_reads_the_items_it_names() {
    let Some(both) = Both::open().await else {
        return;
    };
    let run = async |sql: &'static str| {
        let write = &both.postgres.write;
        sqlx::raw_sql(sql).execute(write).await.expect(sql);
    };
    // Autovacuum would gather statistics whenever it comes to the table.
    run(r#"ALTER TABLE "BaseItems" SET (autovacuum_enabled = false)"#).await;
    // Two items to a group, one of them a version of the other.
    let items: Vec<[String; 5]> = (0..6_000)
        .map(|n| {
            let primary = if n % 2 == 0 {
                "NULL".to_owned()
            } else {
                format!("'P{:05}'", n - 1)
            };
            [
                format!("'P{n:05}'"),
                format!("'{:05}'", n * 7_919 % 6_000),
                format!("'{}'", n / 2),
                "NULL".to_owned(),
                primary,
            ]
        })
        .collect();
    both.add_items("grouped", &items).await;
    for with_statistics in [false, true] {
        if with_statistics {
            run(r#"ANALYZE "BaseItems""#).await;
        }
        let mut read = both.postgres.read.acquire().await.expect("connection");
        assert_eq!(has_statistics(&mut read).await, with_statistics);
        for page in GROUPS_PAGES {
            assert_eq!(both.ids(page, &[]).await.len(), 20);
            let explain = format!("EXPLAIN (COSTS OFF) {}", render(page).expect("renders"));
            let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(explain))
                .fetch_all(&mut *read)
                .await
                .expect("plan");
            let by_id = |line: &String| line.contains(r#"Index Cond: ("Id" = ANY ("#);
            assert!(
                plan.iter().any(by_id),
                "statistics: {with_statistics} {plan:#?}"
            );
        }
    }
}

/// `count` random letters, which PostgreSQL cannot compress.
fn letters(numbers: &mut Numbers, count: usize) -> String {
    let letter = |_| char::from(b'a' + u8::try_from(numbers.below(26)).expect("a letter"));
    (0..count).map(letter).collect()
}

/// The longest path Linux has is stored, and found by the index on paths. A list of
/// paths and the range of those under a folder use it too.
#[tokio::test]
async fn a_path_of_any_length_is_found_by_its_index() {
    let Some(both) = Both::open().await else {
        return;
    };
    let mut numbers = Numbers(0x2289);
    let null = || "NULL".to_owned();
    let items: Vec<[String; 5]> = (0..2_000)
        .map(|n| [format!("'P{n:05}'"), null(), null(), null(), null()])
        .collect();
    both.add_items("paths", &items).await;
    both.write(
        r#"UPDATE "BaseItems" SET "Path" = '/media/' || "Id", "TopParentId" = 'library'"#,
        &[],
    )
    .await;
    let folder = "/shows";
    let (under, end) = (format!("{folder}/"), format!("{folder}0"));
    let long = format!("{under}{}", letters(&mut numbers, 4_095 - under.len()));
    both.write(
        r#"UPDATE "BaseItems" SET "Path" = ?1 WHERE "Id" = 'P00007'"#,
        &[&long],
    )
    .await;
    sqlx::raw_sql(r#"ANALYZE "BaseItems""#)
        .execute(&both.postgres.write)
        .await
        .expect("statistics");
    for (sql, args) in [
        (
            r#"SELECT "Id" FROM "BaseItems" WHERE "Path" = ?1 ORDER BY rowid LIMIT 1"#,
            vec![long.as_str()],
        ),
        (
            r#"SELECT "Id" FROM "BaseItems" WHERE "Path" IN (?1, ?2) ORDER BY "Id" LIMIT 1"#,
            vec![long.as_str(), "/none"],
        ),
        // The items under a folder (`item_persistence_service.rs`, `items_under_roots_sql`).
        (
            r#"SELECT "Id" FROM "BaseItems" WHERE +"TopParentId" IN (?1)
               AND ("Path" = ?2 OR ("Path" >= ?3 AND "Path" < ?4))"#,
            vec!["library", folder, under.as_str(), end.as_str()],
        ),
    ] {
        assert_eq!(both.ids(sql, &args).await, ["P00007"]);
        let explain = format!("EXPLAIN (COSTS OFF) {}", render(sql).expect("renders"));
        let mut query = sqlx::query_scalar(AssertSqlSafe(explain));
        for arg in args {
            query = query.bind(arg);
        }
        let plan: Vec<String> = query.fetch_all(&both.postgres.read).await.expect("plan");
        assert!(
            plan.iter().any(|line| line.contains("IX_BaseItems_Path"))
                && !plan.concat().contains("TopParentId_"),
            "{plan:#?}"
        );
    }
}

/// How many items the page is read from.
const LIBRARY: usize = 21_000;

/// The keys page of an item query (`translate_query.rs`, `KEYS_PAGE`).
fn keys_page(limit: usize, offset: usize) -> String {
    format!(
        r#"SELECT bi.* FROM (SELECT bi.rowid AS "RowId", NULL FROM "BaseItems" AS bi WHERE bi."Type" = 'library'
           ORDER BY bi."SortName" ASC, bi."Id" DESC LIMIT {limit} OFFSET {offset}) AS page_rowids
           CROSS JOIN "BaseItems" AS bi ON bi.rowid = page_rowids."RowId""#
    )
}

/// Adds [`LIBRARY`] items and gives their ids in the order of the page.
async fn add_library(both: &Both) -> Vec<String> {
    // No two neighbours by sort name are neighbours by id. Three share a name.
    let mut expected: Vec<(String, String)> = (0..LIBRARY)
        .map(|n| {
            (
                format!("{:05}", n * 7_919 % LIBRARY / 3),
                format!("I{n:05}"),
            )
        })
        .collect();
    let items: Vec<[String; 5]> = expected
        .iter()
        .map(|(name, id)| {
            let null = || "NULL".to_owned();
            [
                format!("'{id}'"),
                format!("'{name}'"),
                null(),
                null(),
                null(),
            ]
        })
        .collect();
    both.add_items("library", &items).await;
    expected.sort_by(|(name, id), (other_name, other)| name.cmp(other_name).then(other.cmp(id)));
    expected.into_iter().map(|(_, id)| id).collect()
}

/// A page of more than 20,000 items comes in the order of its keys, and so does
/// one behind them. Whatever plan PostgreSQL picks, with statistics of the table or
/// without, it numbers the rows as they leave the `LIMIT`.
#[tokio::test]
async fn a_large_joined_page_keeps_its_order() {
    let Some(both) = Both::open().await else {
        return;
    };
    let run = async |sql: &'static str| {
        sqlx::raw_sql(sql)
            .execute(&both.postgres.write)
            .await
            .expect(sql);
    };
    // Autovacuum would gather statistics whenever it comes to the table.
    run(r#"ALTER TABLE "BaseItems" SET (autovacuum_enabled = false)"#).await;
    let expected = add_library(&both).await;

    assert_eq!(both.ids(&keys_page(LIBRARY, 0), &[]).await, expected);
    assert_eq!(
        both.ids(&keys_page(100, 20_500), &[]).await,
        expected[20_500..20_600]
    );

    let page = render(&keys_page(LIBRARY, 0)).expect("renders");
    let parallel = "SET LOCAL parallel_setup_cost = 0; SET LOCAL parallel_tuple_cost = 0;
        SET LOCAL min_parallel_table_scan_size = 0; SET LOCAL max_parallel_workers_per_gather = 4;";
    let plans = [
        (String::new(), "Limit"),
        (parallel.to_owned(), "Gather Merge"),
        (
            format!(
                "{parallel} SET LOCAL enable_hashjoin = off; SET LOCAL enable_mergejoin = off;"
            ),
            "Nested Loop",
        ),
        (
            format!("{parallel} SET LOCAL enable_hashjoin = off; SET LOCAL enable_nestloop = off;"),
            "Merge Join",
        ),
    ];
    for with_statistics in [false, true] {
        if with_statistics {
            run(r#"ANALYZE "BaseItems""#).await;
        }
        for (settings, holds) in &plans {
            let mut tx = both.postgres.read.begin().await.expect("begin");
            assert_eq!(has_statistics(&mut tx).await, with_statistics);
            sqlx::raw_sql(AssertSqlSafe(settings.as_str()))
                .execute(&mut *tx)
                .await
                .expect("settings");
            let plan: Vec<String> =
                sqlx::query_scalar(AssertSqlSafe(format!("EXPLAIN (COSTS OFF) {page}")))
                    .fetch_all(&mut *tx)
                    .await
                    .expect("plan");
            let mut below = plan
                .iter()
                .map(|line| line.trim_start().trim_start_matches("->  "))
                .skip_while(|line| !line.starts_with("WindowAgg"))
                .skip(1);
            let limit = below.find(|line| {
                // PostgreSQL 19 says which rows the window has, on a line of its own.
                !line.starts_with("Window: ") && !line.starts_with("Subquery Scan on page")
            });
            assert_eq!(limit, Some("Limit"), "{plan:#?}");
            // Without statistics the planner takes the table for a small one, and may
            // choose no parallel plan. With them it has to, or this shows nothing.
            let is_parallel = below.next() == Some("Gather Merge");
            assert!(
                !with_statistics
                    || plan.iter().any(|line| line.contains(holds))
                        && (settings.is_empty() || is_parallel),
                "{settings} {plan:#?}"
            );
            let rows = sqlx::query(AssertSqlSafe(page.as_str()))
                .fetch_all(&mut *tx)
                .await
                .expect("page");
            let found: Vec<String> = rows.iter().map(|row| row.get("Id")).collect();
            assert!(found == expected, "another order: {settings} {plan:#?}");
        }
    }
}
