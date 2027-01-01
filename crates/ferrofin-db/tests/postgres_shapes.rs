//! The queries that PostgreSQL's text turns around find SQLite's rows: a recursive
//! query with several parts that read it, the columns beside a `MIN`, a page of
//! groups, a page that gives a join its order, and a join that looks up a user's
//! rows. A path of any length is found by its index.

use std::fmt::Write as _;

use ferrofin_db::postgres::PostgresPools;
use ferrofin_db::sql::{self, render};
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer, plan};
use ferrofin_db::test_support::{incompressible, sqlite_test_db};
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
        let sqlite = sql::Pool::Sqlite(self.sqlite.clone());
        let postgres = sql::Pool::PostgresWriter(self.postgres.write.clone());
        let expected = statement(sql, args).execute(&sqlite).await.expect("SQLite");
        let written = statement(sql, args).execute(&postgres).await.expect(sql);
        assert_eq!(
            written.rows_affected(),
            expected.rows_affected(),
            "{sql} {args:?}"
        );
    }

    /// The `"Id"` of each row, in order, which has to be the same on both.
    async fn ids(&self, sql: &str, args: &[&str]) -> Vec<String> {
        let [expected, found] =
            [sql::Pool::Sqlite(self.sqlite.clone()), self.reader()].map(async |pool| {
                let rows = statement(sql, args).fetch_all(&pool).await.expect(sql);
                rows.iter()
                    .map(|row| row.get("Id"))
                    .collect::<Vec<String>>()
            });
        let (expected, found) = (expected.await, found.await);
        assert_eq!(found, expected, "{sql} {args:?}");
        found
    }

    /// PostgreSQL has no statistics of these tables until [`Self::plan`] makes them.
    async fn never_analyse_alone(&self) {
        for table in ["BaseItems", "UserData", "ItemValues", "ItemValuesMap"] {
            let off = format!(r#"ALTER TABLE "{table}" SET (autovacuum_enabled = false)"#);
            let done = sqlx::raw_sql(AssertSqlSafe(off));
            let done = done.execute(&self.postgres.write).await;
            done.expect("autovacuum off");
        }
    }

    /// How PostgreSQL runs the statement, `analysed` first or as it is.
    async fn plan(&self, sql: &str, args: &[&str], analysed: bool) -> Vec<String> {
        if analysed {
            let made = sqlx::raw_sql("ANALYZE").execute(&self.postgres.write).await;
            made.expect("ANALYZE");
        }
        plan(&self.reader(), statement(sql, args)).await
    }

    fn reader(&self) -> sql::Pool {
        sql::Pool::Postgres(self.postgres.read.clone())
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

/// A statement of the server's, with texts for its binds.
fn statement<'q>(sql: &str, args: &[&'q str]) -> sql::Query<'q> {
    let query = sql::query(AssertSqlSafe(sql));
    args.iter().fold(query, |query, arg| query.bind(*arg))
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
    both.never_analyse_alone().await;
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
    for analysed in [false, true] {
        for page in GROUPS_PAGES {
            assert_eq!(both.ids(page, &[]).await.len(), 20);
            let plan = both.plan(page, &[], analysed).await;
            let by_id = |line: &String| line.contains(r#"Index Cond: ("Id" = ANY ("#);
            assert!(plan.iter().any(by_id), "{analysed} {plan:#?}");
        }
    }
}

/// The longest path Linux has is stored, and found by the index on paths. A list of
/// paths and the range of those under a folder use it too.
#[tokio::test]
async fn a_path_of_any_length_is_found_by_its_index() {
    let Some(both) = Both::open().await else {
        return;
    };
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
    let long = format!("{under}{}", incompressible(4_095 - under.len()));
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
        let plan = both.plan(sql, &args, false).await;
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

/// The items by the day the user last played them or a version of them, as
/// `SortBy=DatePlayed` sorts them (`translate_query.rs`).
const BY_DATE_PLAYED: &str = r#"SELECT bi."Id" FROM "BaseItems" AS bi ORDER BY (
        SELECT MAX(d."LastPlayedDate") FROM (
            SELECT oud."LastPlayedDate" FROM "UserData" oud
                WHERE oud."ItemId" = bi."Id" AND oud."UserId" = 'U'
            UNION ALL
            SELECT oud."LastPlayedDate" FROM "BaseItems" alt
                CROSS JOIN "UserData" oud ON oud."ItemId" = alt."Id" AND oud."UserId" = 'U'
                WHERE alt."PrimaryVersionId" = bi."Id") AS d) DESC, bi."Id""#;

/// Enough items for PostgreSQL to choose the wrong plan when no rule prevents it.
/// With 6,000 it chooses the right one.
const MANY: usize = 15_000;

/// A sort key that looks up the user's rows finds them by item, before PostgreSQL
/// has analysed the tables and after, and never reads all of them for each item.
#[tokio::test]
async fn a_users_rows_are_looked_up_by_item() {
    let Some(both) = Both::open().await else {
        return;
    };
    both.never_analyse_alone().await;
    let items: Vec<[String; 5]> = (0..MANY)
        .map(|n| {
            let null = || "NULL".to_owned();
            // Every tenth is a version of the one before it.
            let primary = if n % 10 == 9 {
                format!("'I{:05}'", n - 1)
            } else {
                null()
            };
            [format!("'I{n:05}'"), null(), null(), null(), primary]
        })
        .collect();
    both.add_items("library", &items).await;
    both.write(
        r#"INSERT INTO "Users" ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
           "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
           "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess", "HidePlayedInLatest",
           "InternalId", "InvalidLoginAttemptCount", "MaxActiveSessions", "MustUpdatePassword",
           "PasswordResetProviderId", "PlayDefaultAudioTrack", "RememberAudioSelections",
           "RememberSubtitleSelections", "RowVersion", "SubtitleMode", "SyncPlayAccess",
           "Username", "NormalizedUsername")
           VALUES ('U', '', 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, '', 1, 1, 1, 0, 0, 0, 'u', 'U')"#,
        &[],
    )
    .await;
    both.write(
        r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount",
           "PlaybackPositionTicks", "Played", "LastPlayedDate")
           SELECT "Id", 'U', "Id", 0, 1, 0, 1, '2026-01-01 00:00:0' || substr("Id", 6) FROM "BaseItems"
           WHERE "Type" = 'library' ORDER BY "Id" LIMIT 1650"#,
        &[],
    )
    .await;

    // One more than were added: the schema has a placeholder item.
    assert_eq!(both.ids(BY_DATE_PLAYED, &[]).await.len(), MANY + 1);
    let by_item = |line: &&String| line.contains("Index Cond: ") && line.contains(r#""ItemId" = "#);
    for analysed in [false, true] {
        let plan = both.plan(BY_DATE_PLAYED, &[], analysed).await;
        assert_eq!(
            plan.iter().filter(by_item).count(),
            2,
            "{analysed} {plan:#?}"
        );
    }
}

/// The rows an item points at, and theirs (`item_visibility_repository.rs`).
const REACHABLE: &str = r#"WITH RECURSIVE reach("Id") AS (
        SELECT value FROM json_each(?1)
        UNION
        SELECT ref.value FROM reach
        JOIN "BaseItems" b ON b."Id" = reach."Id"
        CROSS JOIN json_each(json_array(b."ParentId", b."OwnerId", b."ChannelId", b."SeasonId", b."SeriesId")) ref
        WHERE ref.value IS NOT NULL
    )
    SELECT * FROM "BaseItems" WHERE "Id" IN (SELECT "Id" FROM reach)"#;

/// [`REACHABLE`] with the columns the visibility checks read of the rows above an item
/// (`item_visibility_repository.rs`, gl-2362).
const HIERARCHY: &str = r#"WITH RECURSIVE reach("Id") AS (
        SELECT value FROM json_each(?1)
        UNION
        SELECT ref.value FROM reach
        JOIN "BaseItems" b ON b."Id" = reach."Id"
        CROSS JOIN json_each(json_array(b."ParentId", b."OwnerId", b."ChannelId", b."SeasonId", b."SeriesId")) ref
        WHERE ref.value IS NOT NULL
    )
    SELECT "Id", "Type", "IsFolder", "ParentId", "OwnerId", "ChannelId", "SeasonId", "SeriesId",
        "Path", "Data", "Tags", "CustomRating", "OfficialRating", "PreferredMetadataCountryCode"
    FROM "BaseItems" WHERE "Id" IN (SELECT "Id" FROM reach)"#;

/// A walk from one item to the rows above it finds each by its id, before PostgreSQL
/// has analysed the table and after, and does not read the whole library, whichever
/// columns it returns.
#[tokio::test]
async fn a_walk_up_from_an_item_reads_no_other() {
    let Some(both) = Both::open().await else {
        return;
    };
    let items: Vec<[String; 5]> = (0..MANY)
        .map(|n| {
            let null = || "NULL".to_owned();
            let parent = if n == 0 {
                null()
            } else {
                format!("'I{:05}'", n / 20)
            };
            [format!("'I{n:05}'"), null(), null(), parent, null()]
        })
        .collect();
    both.never_analyse_alone().await;
    both.add_items("library", &items).await;
    // An item's parent has a twentieth of its number: 14999, 749, 37, 1, 0.
    let args = [r#"["I14999"]"#];
    for walk in [REACHABLE, HIERARCHY] {
        assert_eq!(
            both.ids(&format!(r#"{walk} ORDER BY "Id""#), &args).await,
            ["I00000", "I00001", "I00037", "I00749", "I14999"]
        );
    }
    for analysed in [false, true] {
        for statement in [REACHABLE, HIERARCHY] {
            let plan = both.plan(statement, &args, analysed).await;
            let walk = plan
                .iter()
                .skip_while(|line| !line.contains(r#" on "BaseItems" b"#));
            let walk: Vec<&str> = walk.take(2).map(|line| line.trim()).collect();
            assert!(
                matches!(walk[..], [scan, by] if scan.contains("Index Scan using")
                    && by.starts_with(r#"Index Cond: ("Id" = "#)),
                "{analysed} {plan:#?}"
            );
        }
    }
}

/// The items by their first artist, as `SortBy=Artist` sorts them (`translate_query.rs`).
const BY_ARTIST: &str = r#"SELECT bi."Id" FROM "BaseItems" AS bi ORDER BY (
        SELECT iv."CleanValue" FROM "ItemValuesMap" ivm
            CROSS JOIN "ItemValues" iv ON iv."ItemValueId" = ivm."ItemValueId"
            WHERE ivm."ItemId" = bi."Id" AND iv."Type" = 0
            ORDER BY iv."CleanValue" LIMIT 1), bi."Id""#;

/// A sort key that runs for each item starts from the item's few values, before
/// PostgreSQL has analysed the tables and after, and never from every artist.
#[tokio::test]
async fn a_sort_key_starts_from_its_item() {
    let Some(both) = Both::open().await else {
        return;
    };
    both.never_analyse_alone().await;
    let null = || "NULL".to_owned();
    let items: Vec<[String; 5]> = (0..MANY)
        .map(|n| [format!("'I{n:05}'"), null(), null(), null(), null()])
        .collect();
    both.add_items("library", &items).await;
    // 600 artists and 400 genres; an item has up to two of them, by its number.
    both.write(
        r#"INSERT INTO "ItemValues" ("ItemValueId", "CleanValue", "Type", "Value")
           SELECT DISTINCT 'V' || substr("Id", 4), 'n' || substr("Id", 4),
               CASE WHEN substr("Id", 4) < '600' THEN 0 ELSE 2 END, 'n' || substr("Id", 4)
           FROM "BaseItems" WHERE "Type" = 'library'"#,
        &[],
    )
    .await;
    both.write(
        r#"INSERT INTO "ItemValuesMap" ("ItemValueId", "ItemId")
           SELECT 'V' || substr("Id", 4), "Id" FROM "BaseItems" WHERE "Type" = 'library'
           UNION
           SELECT 'V' || substr("Id", 3, 3), "Id" FROM "BaseItems" WHERE "Type" = 'library'"#,
        &[],
    )
    .await;

    // One more than were added: the schema has a placeholder item.
    assert_eq!(both.ids(BY_ARTIST, &[]).await.len(), MANY + 1);
    for analysed in [false, true] {
        let plan = both.plan(BY_ARTIST, &[], analysed).await;
        for by in [
            r#"Index Cond: ("ItemId" = bi."Id")"#,
            r#"Index Cond: ("ItemValueId" = ivm."ItemValueId")"#,
        ] {
            assert!(
                plan.iter().any(|line| line.trim() == by),
                "{by} {analysed} {plan:#?}"
            );
        }
    }
}

/// The first of three folders' items: PostgreSQL reads no more of a folder than the whole
/// list can hold, a number in the text or a bind.
#[tokio::test]
async fn the_first_of_several_lists_are_the_first_of_each() {
    let Some(both) = Both::open().await else {
        return;
    };
    let folders = ["F0", "F1", "F2"];
    let item = |id: String, name: String, parent: String| {
        [id, name, "NULL".to_owned(), parent, "NULL".to_owned()]
    };
    let parents = folders.map(|id| item(format!("'{id}'"), "'f'".to_owned(), "NULL".to_owned()));
    both.add_items("folder", &parents).await;
    // Four in a row share a name, and one in ten has none.
    let items: Vec<_> = (0..300)
        .map(|n| {
            let name = if n % 10 == 0 {
                "NULL".to_owned()
            } else {
                format!("'{:03}'", n / 4)
            };
            item(format!("'I{n:03}'"), name, format!("'F{}'", n % 3))
        })
        .collect();
    both.add_items("item", &items).await;
    let arm = |n| {
        format!(
            r#"SELECT bi."Id", bi."SortName" FROM "BaseItems" AS bi WHERE bi."ParentId" = ?{n}"#
        )
    };
    let arms = [1, 2, 3].map(arm).join(" UNION ALL ");
    for order in [r#""SortName", "Id""#, r#""SortName" DESC, "Id" DESC"#] {
        let all = both
            .ids(&format!("{arms} ORDER BY {order}"), &folders)
            .await;
        assert_eq!(all.len(), 300);
        for limit in [7, 45] {
            let sql = format!("{arms} ORDER BY {order} LIMIT {limit}");
            assert_eq!(both.ids(&sql, &folders).await, all[..limit]);
            let plan = both.plan(&sql, &folders, false).await.join("\n");
            assert_eq!(plan.matches("Limit").count(), 4, "{plan}");
            let bound = format!("{arms} ORDER BY {order} LIMIT ?4");
            let bound = statement(&bound, &folders).bind(i64::try_from(limit).expect("a limit"));
            let found = bound.fetch_all(&both.reader()).await.expect("PostgreSQL");
            let found: Vec<String> = found.iter().map(|row| row.get("Id")).collect();
            assert_eq!(found, all[..limit]);
        }
    }
}
