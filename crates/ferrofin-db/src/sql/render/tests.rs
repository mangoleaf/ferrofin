//! Each rule's text, and what it refuses. Whether PostgreSQL answers as SQLite
//! does is `tests/postgres_answers.rs`.

use rstest::rstest;

use super::render;
use super::statement::LOOKS;

/// The cause a statement is refused for.
fn refused(sql: &str) -> String {
    render(sql).expect_err(sql).cause
}

#[rstest]
// Placeholders.
#[case("SELECT ?, ?", "SELECT $1, $2")]
#[case("SELECT ?2, ?1, ?2", "SELECT $2, $1, $2")]
#[case("SELECT ?, ?, ?2, ?3", "SELECT $1, $2, $2, $3")]
#[case(
    "SELECT '?', \"a?\", ? -- ?\n, ? /* ? */",
    "SELECT '?', \"a?\", $1, $2"
)]
// Names.
#[case(
    "SELECT Id, \"Name\", rep FROM BaseItems",
    r#"SELECT "Id", "Name", rep FROM "BaseItems""#
)]
#[case(r#"SELECT "a ""b"" ?" FROM t"#, r#"SELECT "a ""b"" ?" FROM t"#)]
#[case("SELECT user FROM t", r#"SELECT "user" FROM t"#)]
#[case(
    "WITH x(a, b) AS (SELECT 1, 2) SELECT a FROM x",
    "WITH x(a, b) AS (SELECT 1, 2) SELECT a FROM x"
)]
// Planner pins.
#[case(
    "SELECT 1 FROM t WHERE +a = 1 AND b > +c",
    "SELECT 1 FROM t WHERE a = 1 AND b > c"
)]
#[case(
    "SELECT a + 1, (a) + 1, -1 + a FROM t",
    "SELECT a + 1, (a) + 1, -1 + a FROM t"
)]
#[case(
    "SELECT a FROM t INDEXED BY IX_a WHERE a = ?",
    "SELECT a FROM t WHERE a = $1"
)]
#[case(
    r#"SELECT a FROM t INDEXED BY "sqlite_autoindex_BaseItems_1" WHERE a = ?"#,
    "SELECT a FROM t WHERE a = $1"
)]
#[case(
    "SELECT a FROM t NOT INDEXED WHERE a = ?",
    "SELECT a FROM t WHERE a = $1"
)]
#[case(
    "SELECT a FROM t CROSS JOIN u ON u.b = t.b",
    "SELECT a FROM t JOIN u ON u.b = t.b"
)]
#[case(
    r#"SELECT MAX(ud.a) FROM t CROSS JOIN "UserData" ud ON ud."ItemId" = t.b AND ud."UserId" = ? WHERE t.c = ?"#,
    r#"SELECT MAX(ud.a) FROM t CROSS JOIN LATERAL (SELECT * FROM "UserData" ud WHERE ud."ItemId" = t.b AND ud."UserId" = $1 OFFSET 0) AS ud WHERE t.c = $2"#
)]
#[case(
    r#"SELECT 1 FROM t CROSS JOIN "UserData" AS ud ON ud."ItemId" = t.b LEFT JOIN u ON u.b = ud."ItemId""#,
    r#"SELECT 1 FROM t CROSS JOIN LATERAL (SELECT * FROM "UserData" AS ud WHERE ud."ItemId" = t.b OFFSET 0) AS ud LEFT JOIN u ON u.b = ud."ItemId""#
)]
// Two in one statement, one of them the end of a subquery, a pin in the condition.
#[case(
    r#"SELECT (SELECT 1 FROM u CROSS JOIN "UserData" v ON v.a = u.a) FROM t CROSS JOIN "UserData" ud ON +ud.b = t.b GROUP BY t.a"#,
    r#"SELECT (SELECT 1 FROM u CROSS JOIN LATERAL (SELECT * FROM "UserData" v WHERE v.a = u.a OFFSET 0) AS v) FROM t CROSS JOIN LATERAL (SELECT * FROM "UserData" ud WHERE ud.b = t.b OFFSET 0) AS ud GROUP BY t.a"#
)]
// What follows the condition stays outside, and so does what another rule adds there.
#[case(
    r#"INSERT OR IGNORE INTO t (a) SELECT ud.a FROM u CROSS JOIN "UserData" ud ON ud.b = u.b"#,
    r#"INSERT INTO t (a) SELECT ud.a FROM u CROSS JOIN LATERAL (SELECT * FROM "UserData" ud WHERE ud.b = u.b OFFSET 0) AS ud ON CONFLICT DO NOTHING"#
)]
#[case(
    r#"SELECT ud.a FROM t CROSS JOIN "UserData" ud ON ud.b = t.b UNION ALL SELECT ud.a FROM u CROSS JOIN "UserData" ud ON ud.b = u.b LIMIT 1"#,
    r#"SELECT ud.a FROM t CROSS JOIN LATERAL (SELECT * FROM "UserData" ud WHERE ud.b = t.b OFFSET 0) AS ud UNION ALL SELECT ud.a FROM u CROSS JOIN LATERAL (SELECT * FROM "UserData" ud WHERE ud.b = u.b OFFSET 0) AS ud LIMIT 1"#
)]
// The same to any table, in a subquery that runs for each row around it.
#[case(
    "SELECT t.a FROM t ORDER BY (SELECT x.a FROM u CROSS JOIN v x ON x.b = u.b WHERE u.c = t.c AND x.d = 1 ORDER BY x.a LIMIT 1), t.b",
    "SELECT t.a FROM t ORDER BY (SELECT x.a FROM u CROSS JOIN LATERAL (SELECT * FROM v x WHERE x.b = u.b OFFSET 0) AS x WHERE u.c = t.c AND x.d = 1 ORDER BY x.a NULLS FIRST LIMIT 1) NULLS FIRST, t.b NULLS FIRST"
)]
#[case(
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM u CROSS JOIN v x ON x.b = u.b CROSS JOIN w AS y ON y.b = x.c WHERE u.c = t.c)",
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM u CROSS JOIN LATERAL (SELECT * FROM v x WHERE x.b = u.b OFFSET 0) AS x CROSS JOIN LATERAL (SELECT * FROM w AS y WHERE y.b = x.c OFFSET 0) AS y WHERE u.c = t.c)"
)]
#[case(
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM w UNION ALL SELECT 1 FROM u CROSS JOIN v x ON x.b = u.b WHERE u.d = 1 ORDER BY t.c)",
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM w UNION ALL SELECT 1 FROM u CROSS JOIN LATERAL (SELECT * FROM v x WHERE x.b = u.b OFFSET 0) AS x WHERE u.d = 1 ORDER BY t.c NULLS FIRST)"
)]
// Not in one that runs once, nor in the part of a `UNION` that names no row outside, nor
// where only a bracket or the join's own condition names one, nor at the top.
#[case(
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM u CROSS JOIN v x ON x.b = t.b)",
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM u JOIN v x ON x.b = t.b)"
)]
#[case(
    "SELECT x.a FROM u CROSS JOIN v x ON x.b = u.b WHERE u.c = 1",
    "SELECT x.a FROM u JOIN v x ON x.b = u.b WHERE u.c = 1"
)]
#[case(
    "SELECT 1 FROM t WHERE t.c IN (SELECT u.c FROM u CROSS JOIN v x ON x.b = u.b WHERE u.d = x.d)",
    "SELECT 1 FROM t WHERE t.c IN (SELECT u.c FROM u JOIN v x ON x.b = u.b WHERE u.d = x.d)"
)]
#[case(
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM u CROSS JOIN v x ON x.b = u.b UNION ALL SELECT 1 FROM w WHERE w.c = t.c)",
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM u JOIN v x ON x.b = u.b UNION ALL SELECT 1 FROM w WHERE w.c = t.c)"
)]
#[case(
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM u CROSS JOIN v x ON x.b = u.b WHERE (u.c = t.c OR u.c = 1))",
    "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM u JOIN v x ON x.b = u.b WHERE (u.c = t.c OR u.c = 1))"
)]
// The same to a table with an index hint.
#[case(
    "SELECT x.a FROM u CROSS JOIN v AS x INDEXED BY i ON x.b = u.b WHERE x.c = 1",
    "SELECT x.a FROM u CROSS JOIN LATERAL (SELECT * FROM v AS x WHERE x.b = u.b OFFSET 0) AS x WHERE x.c = 1"
)]
#[case(
    "SELECT x.a FROM u CROSS JOIN v x INDEXED BY i ON x.b = u.b",
    "SELECT x.a FROM u CROSS JOIN LATERAL (SELECT * FROM v x WHERE x.b = u.b OFFSET 0) AS x"
)]
// The items a folder links to, on one side of an `OR`.
#[case(
    r#"SELECT 1 FROM t WHERE t.a = 1 OR t."Id" IN (SELECT "ChildId" FROM u WHERE u.b = ?)"#,
    r#"SELECT 1 FROM t WHERE t.a = 1 OR t."Id" = ANY (ARRAY(SELECT "ChildId" FROM u WHERE u.b = $1))"#
)]
#[case(
    r#"SELECT 1 FROM t WHERE t."Id" IN (SELECT "ChildId" FROM u) OR t.a = 1"#,
    r#"SELECT 1 FROM t WHERE t."Id" = ANY (ARRAY(SELECT "ChildId" FROM u)) OR t.a = 1"#
)]
#[case(
    r#"SELECT 1 FROM t WHERE t.a = 1 AND t."Id" IN (SELECT "ChildId" FROM u WHERE u.b = ?)"#,
    r#"SELECT 1 FROM t WHERE t.a = 1 AND t."Id" IN (SELECT "ChildId" FROM u WHERE u.b = $1)"#
)]
#[case(
    r#"SELECT 1 FROM t WHERE t.a = 1 OR t."Id" NOT IN (SELECT "ChildId" FROM u)"#,
    r#"SELECT 1 FROM t WHERE t.a = 1 OR t."Id" NOT IN (SELECT "ChildId" FROM u)"#
)]
// The items a tag reaches, by themselves and below a tagged folder.
#[case(
    r#"SELECT 1 FROM t WHERE (t.a IS NULL OR t.a NOT IN (SELECT tag_parent."ItemId" FROM v tag_parent WHERE tag_parent."ParentItemId" IN (SELECT tag_map."ItemId" FROM u tag_map)))"#,
    r#"SELECT 1 FROM t WHERE (t.a IS NULL OR NULLIF(t.a NOT IN (SELECT unnest(ARRAY(SELECT tag_parent."ItemId" FROM v tag_parent WHERE tag_parent."ParentItemId" = ANY (ARRAY(SELECT tag_map."ItemId" FROM u tag_map))))), false) IS NOT NULL)"#
)]
#[case(
    r#"SELECT 1 FROM t WHERE t."Id" NOT IN (SELECT tag_map."ItemId" FROM u tag_map WHERE tag_map.b = ?)"#,
    r#"SELECT 1 FROM t WHERE NULLIF(t."Id" NOT IN (SELECT unnest(ARRAY(SELECT tag_map."ItemId" FROM u tag_map WHERE tag_map.b = $1))), false) IS NOT NULL"#
)]
#[case(
    r#"SELECT 1 FROM t WHERE t.a = 1 OR t."Id" IN (SELECT tag_parent."ItemId" FROM v tag_parent WHERE tag_parent."ParentItemId" IN (SELECT tag_map."ItemId" FROM u tag_map))"#,
    r#"SELECT 1 FROM t WHERE t.a = 1 OR t."Id" IN (SELECT unnest(ARRAY(SELECT tag_parent."ItemId" FROM v tag_parent WHERE tag_parent."ParentItemId" = ANY (ARRAY(SELECT tag_map."ItemId" FROM u tag_map)))))"#
)]
#[case(
    r#"SELECT 1 FROM t WHERE t."Id" NOT IN (SELECT u."ItemId" FROM u)"#,
    r#"SELECT 1 FROM t WHERE t."Id" NOT IN (SELECT u."ItemId" FROM u)"#
)]
// As before the rule: without an `ON`, without an alias, and a join SQLite's text does
// not pin.
#[case(
    "SELECT v.a FROM u CROSS JOIN v INDEXED BY i ON v.b = u.b",
    "SELECT v.a FROM u JOIN v ON v.b = u.b"
)]
#[case(
    r#"SELECT 1 FROM t CROSS JOIN "UserData" ud WHERE ud."ItemId" = t.b"#,
    r#"SELECT 1 FROM t CROSS JOIN "UserData" ud WHERE ud."ItemId" = t.b"#
)]
#[case(
    r#"SELECT 1 FROM t CROSS JOIN "UserData" ON "UserData"."ItemId" = t.b"#,
    r#"SELECT 1 FROM t JOIN "UserData" ON "UserData"."ItemId" = t.b"#
)]
#[case(
    r#"SELECT 1 FROM t JOIN "UserData" ud ON ud."ItemId" = t.b"#,
    r#"SELECT 1 FROM t JOIN "UserData" ud ON ud."ItemId" = t.b"#
)]
#[case(
    "SELECT a FROM t CROSS JOIN u WHERE u.b = t.b",
    "SELECT a FROM t CROSS JOIN u WHERE u.b = t.b"
)]
#[case(
    "SELECT a FROM t CROSS JOIN u JOIN v ON v.b = t.b",
    "SELECT a FROM t CROSS JOIN u JOIN v ON v.b = t.b"
)]
// `IS`.
#[case(
    "SELECT 1 FROM t WHERE a IS ?",
    "SELECT 1 FROM t WHERE a IS NOT DISTINCT FROM $1"
)]
#[case(
    "SELECT 1 FROM t WHERE a IS NOT b",
    "SELECT 1 FROM t WHERE a IS DISTINCT FROM b"
)]
#[case(
    "SELECT 1 FROM t WHERE a IS NULL AND b IS NOT NULL",
    "SELECT 1 FROM t WHERE a IS NULL AND b IS NOT NULL"
)]
#[case(
    "SELECT 1 FROM t WHERE a IS NOT DISTINCT FROM b",
    "SELECT 1 FROM t WHERE a IS NOT DISTINCT FROM b"
)]
// Booleans.
#[case(
    r#"SELECT 1 FROM "UserData" ud WHERE ud."Played" = 1 AND 0 <> ud."Likes""#,
    r#"SELECT 1 FROM "UserData" ud WHERE ud."Played" = TRUE AND FALSE <> ud."Likes""#
)]
#[case(
    r#"SELECT 1 FROM "UserData" WHERE "Played" IS 1 OR "Played" IS NOT 0 OR "Played" IN (0, 1)"#,
    r#"SELECT 1 FROM "UserData" WHERE "Played" IS TRUE OR "Played" IS NOT FALSE OR "Played" IN (FALSE, TRUE)"#
)]
#[case(
    r#"SELECT 1 FROM "UserData" WHERE coalesce("Played", 0) = 0 AND "PlayCount" = 1"#,
    r#"SELECT 1 FROM "UserData" WHERE coalesce("Played", FALSE) = FALSE AND "PlayCount" = 1"#
)]
#[case(
    r#"SELECT max(CASE WHEN "Played" THEN 1 ELSE 0 END) FROM "UserData""#,
    r#"SELECT max(CASE WHEN "Played" THEN 1 ELSE 0 END) FROM "UserData""#
)]
#[case(
    r#"SELECT CASE WHEN a = 1 THEN "Played" ELSE 0 END FROM "UserData""#,
    r#"SELECT CASE WHEN a = 1 THEN "Played" ELSE FALSE END FROM "UserData""#
)]
#[case(
    r#"UPDATE "UserData" SET "Played" = 1, "PlayCount" = 1 WHERE "Id" = 1"#,
    r#"UPDATE "UserData" SET "Played" = TRUE, "PlayCount" = 1 WHERE "Id" = 1"#
)]
#[case(
    r#"INSERT INTO "UserData" ("PlayCount", "Played") VALUES (1, 1), (0, 0)"#,
    r#"INSERT INTO "UserData" ("PlayCount", "Played") VALUES (1, TRUE), (0, FALSE)"#
)]
#[case(
    r#"INSERT INTO "UserData" ("PlayCount", "Played") SELECT 1, 1 UNION SELECT 0, 0"#,
    r#"INSERT INTO "UserData" ("PlayCount", "Played") SELECT 1, TRUE UNION SELECT 0, FALSE"#
)]
#[case("SELECT a FROM t WHERE 1", "SELECT a FROM t WHERE TRUE")]
#[case(
    "SELECT a FROM t WHERE a = 1 AND 0",
    "SELECT a FROM t WHERE a = 1 AND FALSE"
)]
#[case(
    "SELECT a FROM t WHERE 1 AND a = 1",
    "SELECT a FROM t WHERE TRUE AND a = 1"
)]
#[case(
    "SELECT a FROM t WHERE a BETWEEN 0 AND 1 AND NOT 0",
    "SELECT a FROM t WHERE a BETWEEN 0 AND 1 AND NOT FALSE"
)]
#[case(
    "SELECT 1 WHERE EXISTS (SELECT 1 FROM t) = 1",
    "SELECT 1 WHERE EXISTS (SELECT 1 FROM t) = TRUE"
)]
#[case(
    r#"SELECT CAST("Value" AS TEXT) FROM "Permissions""#,
    r#"SELECT CAST(CAST("Value" AS INTEGER) AS TEXT) FROM "Permissions""#
)]
#[case(
    r#"SELECT CAST("Value" AS TEXT) FROM "Preferences""#,
    r#"SELECT CAST("Value" AS TEXT) FROM "Preferences""#
)]
#[case(
    r#"SELECT CAST(COALESCE(SUM(c."RunTimeTicks"), 0) AS BIGINT) FROM "BaseItems" c"#,
    r#"SELECT CAST(COALESCE(SUM(c."RunTimeTicks"), 0) AS BIGINT) FROM "BaseItems" c"#
)]
#[case(
    "SELECT a FROM t WHERE n IN (SELECT CAST(value AS BIGINT) FROM json_each(?1))",
    "SELECT a FROM t WHERE n IN (SELECT CAST(value AS BIGINT) FROM unnest($1::text[] COLLATE \"C\") AS json_each(value))"
)]
#[case(
    r#"SELECT a FROM t WHERE +a IN "Page" AND b NOT IN page AND n = 1"#,
    r#"SELECT a FROM t WHERE a IN (SELECT * FROM "Page") AND b NOT IN (SELECT * FROM page) AND n = 1"#
)]
#[case(
    "SELECT substr(a, 1, ?1), substr(a, 2, length(b)), substr(a, 1, 3) FROM t",
    "SELECT substr(a, 1, CAST($1 AS INTEGER)), substr(a, 2, length(b)), substr(a, 1, 3) FROM t"
)]
#[case(
    "SELECT a IN () FROM t WHERE b NOT IN ( ) AND c COLLATE NOCASE IN ()",
    "SELECT a = ANY ('{}') FROM t WHERE b <> ALL ('{}') AND lower(c COLLATE \"C\") = ANY ('{}')"
)]
#[case(
    "SELECT CAST(j.value AS BIGINT), CAST(json_extract(j.value, '$[1]') AS BIGINT) FROM json_each(?1) j",
    "SELECT CAST(j.value AS BIGINT), CAST(ferrofin_json_extract(j.value, '$[1]') AS BIGINT) FROM ferrofin_json_each($1) j"
)]
#[case(
    r#"SELECT CAST("Played" AS BIGINT), CAST("Played" AS INTEGER) FROM "UserData""#,
    r#"SELECT CAST(CAST("Played" AS INTEGER) AS BIGINT), CAST("Played" AS INTEGER) FROM "UserData""#
)]
// `LIKE`.
#[case(
    "SELECT 1 FROM t WHERE a LIKE ?",
    "SELECT 1 FROM t WHERE a COLLATE \"C\" ILIKE $1 ESCAPE ''"
)]
#[case(
    r"SELECT 1 FROM t WHERE a NOT LIKE ? ESCAPE '\' AND b = 1",
    r#"SELECT 1 FROM t WHERE a COLLATE "C" NOT ILIKE $1 ESCAPE '\' AND b = 1"#
)]
// A `+` before `LIKE` keeps an index away on PostgreSQL too; before `NOT LIKE`, which no
// index serves, it goes.
#[case(
    r#"SELECT 1 FROM t WHERE (+t."Name" LIKE ? OR +lower(t.b) LIKE ?) AND +c = 1"#,
    r#"SELECT 1 FROM t WHERE ((t."Name" || '') COLLATE "C" ILIKE $1 ESCAPE '' OR (lower(t.b COLLATE "C") || '') COLLATE "C" ILIKE $2 ESCAPE '') AND c = 1"#
)]
#[case(
    "SELECT 1 FROM t WHERE +a NOT LIKE ?",
    r#"SELECT 1 FROM t WHERE a COLLATE "C" NOT ILIKE $1 ESCAPE ''"#
)]
// `COLLATE NOCASE`, on both sides whichever names it.
#[case(
    "SELECT 1 FROM t WHERE a COLLATE NOCASE = ?",
    r#"SELECT 1 FROM t WHERE lower(a COLLATE "C") = lower($1 COLLATE "C")"#
)]
#[case(
    "SELECT 1 FROM t WHERE a = b COLLATE NOCASE",
    r#"SELECT 1 FROM t WHERE lower(a COLLATE "C") = lower(b COLLATE "C")"#
)]
#[case(
    "SELECT 1 FROM t WHERE a COLLATE NOCASE IN (?, ?)",
    r#"SELECT 1 FROM t WHERE lower(a COLLATE "C") IN (lower($1 COLLATE "C"), lower($2 COLLATE "C"))"#
)]
#[case(
    "SELECT 1 FROM t WHERE a COLLATE NOCASE IN (SELECT b FROM u)",
    r#"SELECT 1 FROM t WHERE lower(a COLLATE "C") IN (SELECT lower(b COLLATE "C") FROM u)"#
)]
#[case(
    "SELECT COUNT(DISTINCT a COLLATE NOCASE) FROM t",
    r#"SELECT COUNT(DISTINCT lower(a COLLATE "C")) FROM t"#
)]
#[case(
    "SELECT a FROM t ORDER BY a COLLATE NOCASE DESC, b",
    r#"SELECT a FROM t ORDER BY lower(a COLLATE "C") DESC NULLS LAST, b NULLS FIRST"#
)]
// Writes.
#[case(
    "INSERT OR IGNORE INTO t (a) VALUES (?)",
    "INSERT INTO t (a) VALUES ($1) ON CONFLICT DO NOTHING"
)]
#[case(
    "INSERT OR IGNORE INTO t (a) SELECT b FROM u RETURNING a",
    "INSERT INTO t (a) SELECT b FROM u ON CONFLICT DO NOTHING RETURNING a"
)]
#[case(
    "INSERT INTO t (a) VALUES (?) ON CONFLICT(a) DO UPDATE SET b = excluded.b",
    "INSERT INTO t (a) VALUES ($1) ON CONFLICT(a) DO UPDATE SET b = excluded.b"
)]
#[case(
    "INSERT OR IGNORE INTO t (a) SELECT b FROM u ORDER BY b",
    "INSERT INTO t (a) SELECT b FROM u ORDER BY b NULLS FIRST ON CONFLICT DO NOTHING"
)]
#[case(
    r#"INSERT OR IGNORE INTO t (a) SELECT b."Name" FROM "BaseItems" b ORDER BY b."Name" RETURNING a"#,
    r#"INSERT INTO t (a) SELECT b."Name" FROM "BaseItems" b ORDER BY b."Name" NULLS FIRST, "b"."FerrofinSeq" ON CONFLICT DO NOTHING RETURNING a"#
)]
// The rows of a list are added in the list's order.
#[case(
    "INSERT INTO t (a, b) SELECT v.column1, 0 FROM (VALUES (?, ?), (?, ?)) AS v WHERE NOT EXISTS (SELECT 1 FROM t WHERE a = v.column2)",
    r#"INSERT INTO t (a, b) SELECT v.column1, 0 FROM (VALUES ($1, $2, 0), ($3, $4, 1)) AS v WHERE NOT EXISTS (SELECT 1 FROM t WHERE a = v.column2) ORDER BY "v".column3"#
)]
#[case(
    "INSERT OR IGNORE INTO t (a) SELECT v.column1 FROM (VALUES (?), (?)) AS v RETURNING a",
    r#"INSERT INTO t (a) SELECT v.column1 FROM (VALUES ($1, 0), ($2, 1)) AS v ORDER BY "v".column2 ON CONFLICT DO NOTHING RETURNING a"#
)]
#[case(
    "INSERT INTO t (a) SELECT v.column1 FROM (VALUES (?)) AS v",
    "INSERT INTO t (a) SELECT v.column1 FROM (VALUES ($1)) AS v"
)]
#[case(
    "INSERT INTO t (a) SELECT v.column1 FROM (VALUES (?), (?)) AS v ORDER BY v.column1",
    "INSERT INTO t (a) SELECT v.column1 FROM (VALUES ($1), ($2)) AS v ORDER BY v.column1 NULLS FIRST"
)]
#[case(
    "INSERT INTO t (a) SELECT v.column1 FROM (VALUES (?), (?)) AS v GROUP BY v.column1",
    "INSERT INTO t (a) SELECT v.column1 FROM (VALUES ($1), ($2)) AS v GROUP BY v.column1"
)]
#[case(
    "INSERT INTO t (a) SELECT b FROM u ORDER BY b DESC ON CONFLICT(a) DO NOTHING",
    "INSERT INTO t (a) SELECT b FROM u ORDER BY b DESC NULLS LAST ON CONFLICT(a) DO NOTHING"
)]
// An unqualified column of an upsert is the stored row's.
#[case(
    r#"INSERT INTO "T" (a) VALUES (?) ON CONFLICT(a) DO UPDATE SET n = n + 1, "b" = coalesce(excluded."b", "b"), c = CASE WHEN "T".c = 1 THEN d ELSE (SELECT max(e) FROM u) END WHERE f IS NOT excluded.f RETURNING n"#,
    r#"INSERT INTO "T" (a) VALUES ($1) ON CONFLICT(a) DO UPDATE SET n = "T".n + 1, "b" = coalesce(excluded."b", "T"."b"), c = CASE WHEN "T".c = 1 THEN "T".d ELSE (SELECT max(e) FROM u) END WHERE "T".f IS DISTINCT FROM excluded.f RETURNING n"#
)]
#[case(
    "INSERT INTO t AS x (a) VALUES (?) ON CONFLICT(a) DO UPDATE SET n = n + 1",
    r#"INSERT INTO t AS x (a) VALUES ($1) ON CONFLICT(a) DO UPDATE SET n = "x".n + 1"#
)]
#[case("PRAGMA defer_foreign_keys = ON", "SET CONSTRAINTS ALL DEFERRED")]
#[case("SAVEPOINT s", "SAVEPOINT s")]
#[case("ROLLBACK TO s", "ROLLBACK TO s")]
// `rowid`, and the last key of an item query.
#[case(
    r#"SELECT rowid FROM "FerrofinLiveTvTimers" ORDER BY rowid"#,
    r#"SELECT "FerrofinSeq" FROM "FerrofinLiveTvTimers" ORDER BY "FerrofinSeq" NULLS FIRST"#
)]
#[case(
    r#"SELECT bi."Id" FROM "BaseItems" bi ORDER BY bi."SortName" DESC LIMIT 5"#,
    r#"SELECT bi."Id" FROM "BaseItems" bi ORDER BY bi."SortName" DESC NULLS LAST, "bi"."FerrofinSeq" LIMIT 5"#
)]
#[case(
    r#"SELECT bi."Id" FROM "BaseItems" bi ORDER BY bi."SortName", bi."Id""#,
    r#"SELECT bi."Id" FROM "BaseItems" bi ORDER BY bi."SortName" NULLS FIRST, bi."Id" NULLS FIRST"#
)]
#[case(
    r#"SELECT DISTINCT bi."Name" FROM "BaseItems" bi ORDER BY bi."Name""#,
    r#"SELECT DISTINCT bi."Name" FROM "BaseItems" bi ORDER BY bi."Name" NULLS FIRST"#
)]
#[case(
    r#"WITH p AS (SELECT bi.* FROM "BaseItems" bi) SELECT p."Id" FROM p ORDER BY p."Name""#,
    r#"WITH p AS (SELECT bi.* FROM "BaseItems" bi) SELECT p."Id" FROM p ORDER BY p."Name" NULLS FIRST, "p"."FerrofinSeq""#
)]
// The last key of a query of the activity log. It descends when the first key is the
// date, descending.
#[case(
    r#"SELECT a.* FROM "ActivityLogs" a ORDER BY a."DateCreated" DESC, a."Type" LIMIT 5"#,
    r#"SELECT a.* FROM "ActivityLogs" a ORDER BY a."DateCreated" DESC NULLS LAST, a."Type" NULLS FIRST, "a"."Id" DESC LIMIT 5"#
)]
#[case(
    r#"SELECT a.* FROM "ActivityLogs" a ORDER BY a."DateCreated" ASC LIMIT 5"#,
    r#"SELECT a.* FROM "ActivityLogs" a ORDER BY a."DateCreated" ASC NULLS FIRST, "a"."Id" LIMIT 5"#
)]
#[case(
    r#"SELECT a.* FROM "ActivityLogs" a LEFT JOIN "Users" u ON a."UserId" = u."Id" ORDER BY u."Username" DESC, a."DateCreated" DESC"#,
    r#"SELECT a.* FROM "ActivityLogs" a LEFT JOIN "Users" u ON a."UserId" = u."Id" ORDER BY u."Username" DESC NULLS LAST, a."DateCreated" DESC NULLS LAST, "a"."Id""#
)]
#[case(
    r#"SELECT a.* FROM "ActivityLogs" a LEFT JOIN "Users" u ON a."UserId" = u."Id" ORDER BY u."Id""#,
    r#"SELECT a.* FROM "ActivityLogs" a LEFT JOIN "Users" u ON a."UserId" = u."Id" ORDER BY u."Id" NULLS FIRST, "a"."Id""#
)]
#[case(
    r#"SELECT a.* FROM "ActivityLogs" a ORDER BY a."Type", a."Id" DESC"#,
    r#"SELECT a.* FROM "ActivityLogs" a ORDER BY a."Type" NULLS FIRST, a."Id" DESC NULLS LAST"#
)]
#[case(
    r#"SELECT * FROM "ActivityLogs" ORDER BY "Id" DESC NULLS LAST"#,
    r#"SELECT * FROM "ActivityLogs" ORDER BY "Id" DESC NULLS LAST"#
)]
#[case(
    r#"SELECT x."Name" FROM (SELECT * FROM "ActivityLogs" ORDER BY "DateCreated" DESC LIMIT 5) x"#,
    r#"SELECT x."Name" FROM (SELECT * FROM "ActivityLogs" ORDER BY "DateCreated" DESC NULLS LAST, "ActivityLogs"."Id" DESC LIMIT 5) x"#
)]
// Not where the rows are no entries.
#[case(
    r#"SELECT u."Id" FROM "Users" u LEFT JOIN "ActivityLogs" a ON a."UserId" = u."Id" ORDER BY u."Username""#,
    r#"SELECT u."Id" FROM "Users" u LEFT JOIN "ActivityLogs" a ON a."UserId" = u."Id" ORDER BY u."Username" NULLS FIRST"#
)]
#[case(
    r#"SELECT a."Id" FROM "ActivityLogs" a WHERE a."Type" IN (SELECT t.b FROM t ORDER BY t.b LIMIT 5)"#,
    r#"SELECT a."Id" FROM "ActivityLogs" a WHERE a."Type" IN (SELECT t.b FROM t ORDER BY t.b NULLS FIRST LIMIT 5)"#
)]
#[case(
    r#"INSERT INTO "ActivityLogs" ("Name") SELECT t.b FROM t ORDER BY t.b"#,
    r#"INSERT INTO "ActivityLogs" ("Name") SELECT t.b FROM t ORDER BY t.b NULLS FIRST"#
)]
#[case(
    r#"SELECT "Type" FROM "ActivityLogs" UNION SELECT "Name" FROM "ActivityLogs" ORDER BY "Type""#,
    r#"SELECT "Type" FROM "ActivityLogs" UNION SELECT "Name" FROM "ActivityLogs" ORDER BY "Type" NULLS FIRST"#
)]
#[case(
    r#"SELECT DISTINCT a."Type" FROM "ActivityLogs" a ORDER BY a."Type""#,
    r#"SELECT DISTINCT a."Type" FROM "ActivityLogs" a ORDER BY a."Type" NULLS FIRST"#
)]
#[case(
    r#"SELECT a."Type", COUNT(*) FROM "ActivityLogs" a GROUP BY a."Type" ORDER BY a."Type""#,
    r#"SELECT a."Type", COUNT(*) FROM "ActivityLogs" a GROUP BY a."Type" ORDER BY a."Type" NULLS FIRST"#
)]
#[case(
    r#"SELECT MAX(a."DateCreated") FROM "ActivityLogs" a ORDER BY 1"#,
    r#"SELECT MAX(a."DateCreated") FROM "ActivityLogs" a ORDER BY 1 NULLS FIRST"#
)]
#[case(
    "SELECT a, row_number() OVER (PARTITION BY b ORDER BY c DESC) FROM t",
    "SELECT a, row_number() OVER (PARTITION BY b ORDER BY c DESC NULLS LAST) FROM t"
)]
#[case(
    "SELECT t.a AS a FROM t ORDER BY +a",
    "SELECT t.a AS a FROM t ORDER BY a NULLS FIRST"
)]
#[case(
    r#"SELECT p."Value" = 1 FROM "Permissions" p UNION SELECT p."Value" = 1 FROM "Preferences" p"#,
    r#"SELECT p."Value" = TRUE FROM "Permissions" p UNION SELECT p."Value" = 1 FROM "Preferences" p"#
)]
#[case(
    r#"INSERT INTO "FerrofinMeta" ("Value") VALUES (?) ON CONFLICT("Key") DO UPDATE SET "Value" = excluded."Value""#,
    r#"INSERT INTO "FerrofinMeta" ("Value") VALUES ($1) ON CONFLICT("Key") DO UPDATE SET "Value" = excluded."Value""#
)]
#[case(
    "SELECT a FROM t ORDER BY a DESC NULLS FIRST",
    "SELECT a FROM t ORDER BY a DESC NULLS FIRST"
)]
// One row per group, or of two queries: `"FerrofinSeq"` is none of theirs.
#[case(
    r#"SELECT bi."Name" FROM "BaseItems" bi GROUP BY bi."Name" ORDER BY bi."Name""#,
    r#"SELECT bi."Name" FROM "BaseItems" bi GROUP BY bi."Name" ORDER BY bi."Name" NULLS FIRST"#
)]
#[case(
    r#"SELECT "Name" FROM "BaseItems" UNION SELECT "Name" FROM "BaseItems" ORDER BY "Name""#,
    r#"SELECT "Name" FROM "BaseItems" UNION SELECT "Name" FROM "BaseItems" ORDER BY "Name" NULLS FIRST"#
)]
// `LIMIT -1`.
#[case("SELECT a FROM t LIMIT -1 OFFSET ?", "SELECT a FROM t OFFSET $1")]
#[case("SELECT a FROM t LIMIT -20", "SELECT a FROM t")]
#[case("SELECT a FROM t LIMIT 10", "SELECT a FROM t LIMIT 10")]
// Functions.
#[case(
    "SELECT max(a, b), min(a, ?), max(a) FROM t",
    "SELECT CASE WHEN (a) IS NULL OR (b) IS NULL THEN NULL ELSE GREATEST(a, b) END, \
     CASE WHEN (a) IS NULL OR ($1) IS NULL THEN NULL ELSE LEAST(a, $1) END, max(a) FROM t"
)]
#[case(
    "SELECT lower(a), upper(?)",
    r#"SELECT lower(a COLLATE "C"), upper($1 COLLATE "C")"#
)]
#[case("SELECT GROUP_CONCAT(a) FROM t", "SELECT string_agg(a, ',') FROM t")]
#[case(
    "SELECT ferrofin_now_ms() FROM t",
    "SELECT (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint FROM t"
)]
#[case(
    "SELECT pg_notify('ferrofin_bus', ?1)",
    "SELECT pg_notify('ferrofin_bus', $1)"
)]
#[case(
    "SELECT group_concat(a, '|') FROM t",
    "SELECT string_agg(a, '|') FROM t"
)]
#[case(
    "SELECT json_object('a', ?, 'b', json(?))",
    "SELECT CAST(ferrofin_json(json_build_object('a', $1, 'b', ferrofin_json($2))) AS TEXT)"
)]
#[case(
    "SELECT json_patch(a, CASE WHEN b THEN json_object('c', d) ELSE '{}' END) FROM t",
    "SELECT ferrofin_json_patch(a, CASE WHEN b THEN json_build_object('c', d) ELSE '{}' END) FROM t"
)]
#[case(
    "SELECT json_extract(a, '$.b'), json_type(a), json_valid(a), json_set(a, '$.b', ?) FROM t",
    "SELECT ferrofin_json_extract(a, '$.b'), ferrofin_json_type(a), ferrofin_json_valid(a), \
     ferrofin_json_set(a, '$.b', $1) FROM t"
)]
#[case(
    "SELECT julianday(a), typeof(a), printf('%s', a) FROM t",
    "SELECT ferrofin_julianday(a), ferrofin_typeof(a), ferrofin_printf('%s', a) FROM t"
)]
#[case(
    "SELECT a FROM t WHERE CAST(json_extract(a, '$.b') AS BIGINT) > 9 ORDER BY CAST(json_extract(a, '$.b') AS BIGINT)",
    "SELECT a FROM t WHERE CAST(ferrofin_json_extract(a, '$.b') AS BIGINT) > 9 ORDER BY CAST(ferrofin_json_extract(a, '$.b') AS BIGINT) NULLS FIRST"
)]
#[case(
    "SELECT a FROM t WHERE a NOT IN (1, ?) AND b NOT BETWEEN ? AND 3",
    "SELECT a FROM t WHERE a NOT IN (1, $1) AND b NOT BETWEEN $2 AND 3"
)]
#[case(
    "SELECT json(a -> '$.b') FROM t",
    "SELECT ferrofin_json(a -> '$.b') FROM t"
)]
#[case(
    "SELECT json_array(?, NULL)",
    "SELECT CAST(ferrofin_json(json_build_array($1, NULL)) AS TEXT)"
)]
#[case(
    "SELECT value FROM json_each(?) WHERE instr(value, ?)",
    "SELECT value FROM unnest($1::text[] COLLATE \"C\") AS json_each(value) WHERE strpos(value, $2)"
)]
#[case(
    "SELECT substr(a, 1, 3), substr(a, length(?) + 1) FROM t",
    "SELECT substr(a, 1, 3), substr(a, length($1) + 1) FROM t"
)]
#[case(
    "SELECT a || '/' || b FROM t WHERE a == b",
    "SELECT a || '/' || b FROM t WHERE a = b"
)]
// What the guide stores clean, by whatever alias.
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" airing JOIN c ON c.a = airing."ChannelId" WHERE ferrofin_clean_value(airing."Title") = ?"#,
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" airing JOIN c ON c.a = airing."ChannelId" WHERE airing."CleanTitle" = $1"#
)]
#[case(
    r#"SELECT ferrofin_clean_value(Title) FROM "FerrofinLiveTvPrograms""#,
    r#"SELECT "CleanTitle" FROM "FerrofinLiveTvPrograms""#
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" g WHERE EXISTS (SELECT 1 FROM json_each(g."Genres") WHERE ferrofin_clean_value("value") IN (?,?)) AND g."IsNew" = 1"#,
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" g WHERE EXISTS (SELECT 1 FROM ferrofin_json_each(g."CleanGenres") WHERE "value" = ANY ($1)) AND g."IsNew" = TRUE"#
)]
fn a_statement_is_rendered(#[case] sqlite: &str, #[case] postgres: &str) {
    assert_eq!(render(sqlite).as_deref(), Ok(postgres));
}

/// Whatever follows the condition of a pinned join is outside its subquery.
#[rstest]
fn a_pinned_join_ends_with_its_condition(
    #[values(
        "JOIN v ON v.c = u.c",
        "CROSS JOIN v",
        "LEFT JOIN v ON v.c = u.c",
        "INNER JOIN v ON v.c = u.c",
        ", v",
        "WHERE u.c = 1",
        "GROUP BY u.c",
        "HAVING count(*) > 1",
        "ORDER BY u.c",
        "LIMIT 1",
        "UNION SELECT 1",
        "RETURNING a",
        "ON CONFLICT (a) DO UPDATE SET a = 1"
    )]
    after: &str,
) {
    let sqlite = format!(
        r#"INSERT INTO t (a) SELECT 1 FROM u CROSS JOIN "UserData" ud ON ud.b = u.b {after}"#
    );
    let postgres = render(&sqlite).expect(after);
    let (_, inside) = postgres.split_once(" LATERAL (").expect(&postgres);
    let (inside, _) = inside.split_once(" OFFSET 0) AS ud").expect(&postgres);
    assert_eq!(inside, r#"SELECT * FROM "UserData" ud WHERE ud.b = u.b"#);
}

#[rstest]
#[case("SELECT frobnicate(a) FROM t", "the function frobnicate")]
#[case("SELECT total_changes()", "the function total_changes")]
#[case("SELECT a FROM t WHERE b GLOB ?", "the keyword GLOB")]
#[case("SELECT CURRENT_TIMESTAMP", "the keyword CURRENT_TIMESTAMP")]
#[case("SELECT a / 2 FROM t", "the operator /")]
#[case(
    "SELECT a || b + 1 FROM t",
    "|| beside arithmetic with no brackets around it"
)]
#[case("SELECT a % 2 FROM t", "the operator %")]
#[case("SELECT a & 2 FROM t", "the operator &")]
#[case("SELECT a | 2 FROM t", "the operator |")]
#[case("SELECT ~a FROM t", "the operator ~")]
#[case("SELECT a << 2 FROM t", "the operator <<")]
#[case("SELECT a >> 2 FROM t", "the operator >>")]
#[case("SELECT a ->> 'b' FROM t", "the operator ->>")]
#[case("SELECT json(a) -> '$.b' FROM t", "-> on what json(…) makes")]
#[case(
    "SELECT json(json_array(1) -> '$[0]') FROM t",
    "-> on what json(…) makes"
)]
#[case(
    "SELECT json(json_object('b', 1) -> '$.b') FROM t",
    "-> on what json(…) makes"
)]
#[case("SELECT name FROM sqlite_master", "SQLite's own table sqlite_master")]
#[case(
    r#"SELECT "seq" FROM "sqlite_sequence""#,
    "SQLite's own table sqlite_sequence"
)]
#[case("SELECT a FROM t LIMIT -?", "LIMIT of a negated expression")]
#[case("SELECT CAST(a) FROM t", "CAST with no type")]
#[case(
    "SELECT CAST(\"Value\" AS TEXT) FROM a, b",
    "CAST of what may be a boolean"
)]
#[case(
    "SELECT group_concat(a, b, c) FROM t",
    "GROUP_CONCAT with these arguments"
)]
#[case("SELECT max(json_extract(a, '$.b')) FROM t", "max of a JSON value")]
#[case("SELECT min(a, value) FROM json_each(?)", "min of a JSON value")]
#[case(
    "SELECT a FROM t ORDER BY coalesce(json_extract(a, '$.b'), 0)",
    "a JSON value as a sort key"
)]
#[case("SELECT a FROM t WHERE a -> '$.b' < 9", "< on a JSON value")]
#[case(
    "SELECT a FROM t WHERE json_extract(a, '$.b') BETWEEN 9 AND 10",
    "BETWEEN on a JSON value"
)]
#[case("PRAGMA foreign_keys", "a PRAGMA statement")]
#[case("CREATE TABLE t (a)", "a CREATE statement")]
#[case("INSERT OR REPLACE INTO t (a) VALUES (1)", "INSERT OR REPLACE")]
#[case(
    "INSERT OR IGNORE INTO t (a) VALUES (1) ON CONFLICT (a) DO NOTHING",
    "INSERT OR IGNORE with an ON CONFLICT"
)]
#[case("INSERT INTO t VALUES (1)", "an INSERT with no list of columns")]
#[case(
    "SELECT rowid FROM \"Users\"",
    "the rowid of a table that has no \"FerrofinSeq\""
)]
#[case("SELECT a FROM t WHERE a IN json_each(b)", "IN with no list")]
#[case(
    "SELECT a FROM t WHERE a COLLATE NOCASE IN page",
    "COLLATE NOCASE with IS, LIKE, BETWEEN, SET or IN a table"
)]
#[case("SELECT CAST(a AS INTEGER) FROM t", "CAST of this to INTEGER")]
#[case("SELECT CAST(a AS BIGINT) FROM t", "CAST of this to BIGINT")]
#[case("SELECT CAST(? AS BIGINT)", "CAST of this to BIGINT")]
#[case(
    "SELECT CAST(t.value AS BIGINT) FROM t, json_each(t.a)",
    "CAST of this to BIGINT"
)]
#[case("SELECT CAST(2.5 AS BIGINT)", "CAST of this to BIGINT")]
#[case(
    "SELECT CAST(SUM(\"CriticRating\") AS BIGINT) FROM t",
    "CAST of this to BIGINT"
)]
#[case("SELECT CAST(COUNT(*) AS INTEGER) FROM t", "CAST of this to INTEGER")]
#[case("SELECT CAST(a AS REAL) FROM t", "CAST of this to REAL")]
#[case(
    "SELECT CAST(t.\"CriticRating\" AS TEXT) FROM t",
    "CAST of this to TEXT"
)]
#[case(
    "SELECT CAST(coalesce(max(\"CriticRating\"), 0) AS TEXT) FROM t",
    "CAST of this to TEXT"
)]
#[case("SELECT CAST(julianday(a) AS TEXT) FROM t", "CAST of this to TEXT")]
#[case("SELECT \"CriticRating\" || '%' FROM t", "a fraction in ||")]
#[case("SELECT 'r' || (\"CriticRating\" * 2) FROM t", "a fraction in ||")]
#[case(
    "SELECT json_object('r', \"CriticRating\") FROM t",
    "a fraction in json_object"
)]
#[case(
    "SELECT substr(a, -3) FROM t",
    "substr from a place that is neither a number above 0 nor length(…) + 1"
)]
#[case(
    "SELECT a FROM t GROUP BY a COLLATE NOCASE",
    "COLLATE outside a comparison, a sort key or a COUNT(DISTINCT …)"
)]
#[case(
    "SELECT a FROM t WHERE a COLLATE NOCASE LIKE ?",
    "COLLATE NOCASE with IS, LIKE, BETWEEN, SET or IN a table"
)]
#[case(
    "SELECT json_object('a', json_extract(b, '$.c')) FROM t",
    "JSON inside json_object, which would store a number as a string (json(…) keeps it)"
)]
#[case(
    "SELECT \"Played\" || '' FROM \"UserData\"",
    "a boolean, or what may be one, in ||"
)]
#[case(
    "SELECT 1 FROM \"UserData\" WHERE +\"Played\" LIKE ?",
    "a boolean, or what may be one, in + before LIKE"
)]
#[case(
    "SELECT 1 FROM t WHERE +\"CriticRating\" LIKE ?",
    "a fraction in + before LIKE"
)]
#[case(
    "SELECT 1 FROM a, b WHERE \"Value\" = 1",
    "0 or 1 beside what may be a boolean"
)]
#[case(
    "SELECT json_array(a -> '$.b') FROM t",
    "JSON inside json_array, which would store a number as a string (json(…) keeps it)"
)]
#[case(
    "SELECT json_set(a, '$.b', json_extract(a, '$.c')) FROM t",
    "JSON inside json_set, which would store a number as a string (json(…) keeps it)"
)]
#[case(
    "SELECT json_group_array(json(a)) FROM t",
    "JSON inside json_group_array"
)]
#[case(
    "SELECT json_object('a', b = 1) FROM t",
    "a boolean, or what may be one, in json_object"
)]
#[case(
    "UPDATE \"FerrofinMeta\" SET \"Value\" = a = 1",
    "a boolean, or what may be one, in a column that is none"
)]
#[case(
    "INSERT INTO \"FerrofinMeta\" (\"Value\") SELECT EXISTS (SELECT 1 FROM t)",
    "a boolean, or what may be one, in a column that is none"
)]
#[case(
    "SELECT max(a) AS a FROM t GROUP BY b ORDER BY a COLLATE NOCASE",
    "the sort key a, a name the select list gives"
)]
#[case(
    "SELECT b AS a FROM t ORDER BY +a",
    "the sort key a, a name the select list gives"
)]
#[case("SELECT ?0", "the placeholder ?0")]
#[case(
    "SELECT ?5, ?2, ?",
    "a bare ? after a numbered one, which SQLite and sqlx number apart"
)]
#[case(
    "SELECT ?1, ?",
    "a bare ? after a numbered one, which SQLite and sqlx number apart"
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p WHERE ferrofin_clean_value(p."EpisodeTitle") = ?"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p JOIN "BaseItems" b ON b."Id" = p."Id" WHERE ferrofin_clean_value(b."Title") = ?"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT ferrofin_clean_value(p."Title" || ?) FROM "FerrofinLiveTvPrograms" p"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT ferrofin_clean_value(?) FROM "FerrofinLiveTvPrograms" p"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "BaseItems" p JOIN "FerrofinLiveTvPrograms" q ON q."Id" = p."Id" WHERE ferrofin_clean_value(p."Title") = ?"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p JOIN "BaseItems" b ON b."Id" = p."Id" WHERE ferrofin_clean_value("Title") = ?"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "BaseItems" p WHERE EXISTS (SELECT 1 FROM json_each(p."Genres") WHERE ferrofin_clean_value("value") = ?)"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM json_each(?) WHERE ferrofin_clean_value("value") = ?"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p WHERE EXISTS (SELECT 1 FROM json_each(p."Genres", '$') WHERE ferrofin_clean_value("value") = ?)"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p WHERE EXISTS (SELECT 1 FROM json_each(p."Genres"), "BaseItems" b WHERE ferrofin_clean_value("value") = ?)"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p WHERE EXISTS (SELECT 1 FROM json_each(p."Genres") WHERE ferrofin_clean_value("value" || ?) = ?)"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p WHERE EXISTS (SELECT 1 FROM json_each(p."Genres") WHERE ferrofin_clean_value("key") = ? AND "value" = ?)"#,
    "ferrofin_clean_value of what is not stored clean"
)]
// The genres are read as they are, too.
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p WHERE EXISTS (SELECT 1 FROM json_each(p."Genres") WHERE ferrofin_clean_value("value") = ? OR "value" = ?)"#,
    "ferrofin_clean_value of what is not stored clean"
)]
#[case(
    r#"SELECT 1 FROM "FerrofinLiveTvPrograms" p WHERE EXISTS (SELECT * FROM json_each(p."Genres") WHERE ferrofin_clean_value("value") = ?)"#,
    "ferrofin_clean_value of what is not stored clean"
)]
fn a_form_no_rule_knows_is_refused(#[case] sql: &str, #[case] cause: &str) {
    assert_eq!(refused(sql), cause);
}

/// Which cause a broken or an ambiguous statement gets is not pinned word for
/// word, only that it is refused.
#[rstest]
#[case("SELECT 1; SELECT 2")]
#[case("SELECT a FROM t WHERE a = b LIKE c")]
#[case("SELECT a FROM t WHERE a IS b = c")]
#[case("SELECT a FROM t WHERE a BETWEEN 1")]
#[case("SELECT (1")]
fn what_is_no_clear_statement_is_refused(#[case] sql: &str) {
    refused(sql);
}

/// A text no database would take is an error, never a panic.
#[test]
fn a_broken_statement_does_not_panic() {
    for sql in [
        r#"INSERT OR IGNORE INTO "UserData" AS u (a, "Played") SELECT DISTINCT max(a, b), 1 FROM t INDEXED BY i WHERE a COLLATE NOCASE IN (?) ORDER BY +a DESC LIMIT -1 RETURNING a"#,
        r#"WITH p(a) AS (SELECT CAST(count(*) AS BIGINT) FROM "BaseItems" b CROSS JOIN u ON b.rowid IS NOT u.a) UPDATE t SET "Played" = 1 WHERE a IN p AND b NOT IN () AND c BETWEEN ? AND ?"#,
        r"SELECT CASE WHEN a LIKE ? ESCAPE '\' THEN json_object('a', b) ELSE substr(a, 1, ?) END, group_concat(DISTINCT a) FROM json_each(?) j WHERE NOT EXISTS (SELECT 1) AND lower(j.value) || 'a' = ? COLLATE NOCASE GROUP BY 1",
        "SELECT a FROM t WHERE +a LIKE ? OR + b || c LIKE ?",
        "INSERT INTO t (a) VALUES (?), (1) ON CONFLICT(a) DO UPDATE SET b = coalesce(excluded.b, b), c = c + 1 WHERE c IS NULL",
    ] {
        let words: Vec<&str> = sql.split(' ').collect();
        for at in 0..words.len() {
            let _ = render(&words[..at].join(" "));
            let _ = render(&words[at..].join(" "));
            let _ = render(&[&words[..at], &words[at + 1..]].concat().join(" "));
        }
    }
}

/// The error names the statement, on one line.
#[test]
fn the_error_names_the_form_and_the_statement() {
    let error = render("SELECT frobnicate(a)\n  FROM t").expect_err("refused");
    assert_eq!(
        error.to_string(),
        "no PostgreSQL text for the function frobnicate, in: SELECT frobnicate(a) FROM t"
    );
}

/// How a user's permissions are read (`user_manager.rs`): as text, beside the
/// preferences, and compared with `"1"`. A boolean cast to text is `true` on
/// PostgreSQL, so without the detour every permission would read as denied, with
/// no error.
#[test]
fn a_permission_read_as_text_stays_0_or_1() {
    let sqlite = r#"SELECT 0 AS "Src", "Kind", CAST("Value" AS TEXT) AS "Value"
           FROM "Permissions" WHERE "UserId" = ?1
           UNION ALL
           SELECT 1, "Kind", "Value" FROM "Preferences" WHERE "UserId" = ?1"#;
    assert_eq!(
        render(sqlite).as_deref(),
        Ok(
            r#"SELECT 0 AS "Src", "Kind", CAST(CAST("Value" AS INTEGER) AS TEXT) AS "Value" FROM "Permissions" WHERE "UserId" = $1 UNION ALL SELECT 1, "Kind", "Value" FROM "Preferences" WHERE "UserId" = $1"#
        )
    );
}

/// A list can hold 31,000 values. A rule that reads the whole statement for each
/// of them takes a second.
#[rstest]
#[case(r#"SELECT 1 FROM "BaseItems" bi WHERE bi."Id" IN ("#, "?", ", ", ")")]
#[case(r#"SELECT 1 FROM "BaseItems" WHERE "Id" NOT IN ("#, "?", ", ", ")")]
#[case(r#"SELECT 1 FROM "BaseItems" bi WHERE "#, r#"bi."Id" = ?"#, " OR ", "")]
#[case(
    r#"SELECT 1 FROM "BaseItems" bi WHERE "#,
    r#"bi."IsFolder" = 1"#,
    " AND ",
    ""
)]
#[case(
    r#"INSERT INTO "ItemValuesMap" ("ItemId", "ItemValueId") VALUES "#,
    "(?, ?)",
    ", ",
    ""
)]
fn a_longer_list_costs_no_more_per_value(
    #[case] start: &str,
    #[case] value: &str,
    #[case] between: &str,
    #[case] end: &str,
) {
    let looks = |values: usize| {
        let list = vec![value; values].join(between);
        let before = LOOKS.get();
        render(&format!("{start}{list}{end}")).expect("rendered");
        LOOKS.get() - before
    };
    // Ten times the values take ten times the looks, and one more is slack.
    let (short, long) = (looks(1_000), looks(10_000));
    assert!(long < 11 * short, "{short} looks, then {long}");
}
