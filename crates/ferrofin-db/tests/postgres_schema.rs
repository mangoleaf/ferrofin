//! The PostgreSQL schema has what the SQLite one has, and nothing else.
//!
//! Both chains are migrated from nothing and read back into one form:
//! tables, columns (kind, NOT NULL, default, key, generated or not), foreign keys,
//! indexes and the number of CHECKs. What may differ is listed below.
//! That a column is a BIGINT, an INTEGER or a BOOLEAN is not compared, since
//! SQLite has INTEGER for all three: `postgres_entities.rs` reads them.

use std::collections::{BTreeMap, BTreeSet};

use ferrofin_db::live_tv_clean;
use ferrofin_db::postgres::schema::{self, SEEDED_ROWS, SeededRow};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::sqlite_test_db;
use sqlx::migrate::Migrate as _;
use sqlx::postgres::PgPool;
use sqlx::{AssertSqlSafe, FromRow, SqlitePool};

/// The tables whose rows are read in the order they were added: by `rowid` on
/// SQLite, by this generated column on PostgreSQL.
const ORDERED_BY_FERROFIN_SEQ: [&str; 7] = [
    "BaseItemImageInfos",
    "BaseItems",
    "FerrofinLiveTvListingProviders",
    "FerrofinLiveTvSeriesTimers",
    "FerrofinLiveTvTimers",
    "FerrofinLiveTvTunerHosts",
    "FerrofinPlaylistShares",
];

/// The one index on it, for the page read that joins back on `rowid`.
const FERROFIN_SEQ_INDEX: &str = "FerrofinIX_BaseItems_Seq";

/// The one index that is no btree. It takes a text of any length, and has no order.
const PATH_INDEX: &str = "IX_BaseItems_Path";

/// What an index is called on PostgreSQL, which cuts a name after 63 bytes.
fn index_name(sqlite: &str) -> String {
    if sqlite.len() <= 63 {
        return sqlite.to_owned();
    }
    sqlite
        .replace("SeriesPresentationUniqueKey", "SeriesPUK")
        .replace("PresentationUniqueKey", "PUK")
}

/// A column, less its name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Column {
    /// `INTEGER`, `REAL`, `TEXT` or `BLOB`; on PostgreSQL the type itself when it
    /// stands for none of them.
    kind: String,
    /// Also true of a primary key's columns, which SQLite does not always say.
    not_null: bool,
    /// The default's text, as SQLite writes it.
    default: Option<String>,
    /// The place in the primary key from 1, or 0.
    key: i64,
    /// Whether the database gives a new row its value.
    generated: bool,
}

/// An index: unique or not, its columns, its [`condition`].
type Index = (bool, Vec<String>, Option<String>);

/// A foreign key: column, table, column, on update, on delete.
type ForeignKey = (String, String, String, String, String);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Table {
    columns: BTreeMap<String, Column>,
    foreign_keys: BTreeSet<ForeignKey>,
    indexes: BTreeMap<String, Index>,
    checks: usize,
}

type Schema = BTreeMap<String, Table>;

/// A `WHERE` with one spelling: parentheses only around an `OR`, where they mean
/// something, and `"X" = 1` as `"X"`.
fn condition(sql: &str) -> String {
    // Each open parenthesis: all its text, and the text at its own depth.
    let mut open = vec![(String::new(), String::new())];
    for c in format!("({sql})").chars() {
        match c {
            '(' => open.push(Default::default()),
            ')' => {
                let (text, own) = open.pop().expect("balanced");
                let (outer, _) = open.last_mut().expect("balanced");
                outer.extend(if own.contains(" OR ") {
                    [" ( ", &text, " ) "]
                } else {
                    [" ", &text, " "]
                });
            }
            c => {
                let (text, own) = open.last_mut().expect("balanced");
                text.push(c);
                own.push(c);
            }
        }
    }
    let flat: Vec<&str> = open[0].0.split_whitespace().collect();
    let flat = flat.join(" ").replace("\" = 1", "\"");
    // PostgreSQL renders `x IN (a, b)` as `x = ANY ARRAY[a::text, b::text]`;
    // SQLite keeps the `IN` form. Compare them as the same predicate, keeping
    // anything after the array's closing bracket.
    let mut normalized = String::with_capacity(flat.len());
    let mut rest = flat.as_str();
    while let Some((before, after)) = rest.split_once(" = ANY ARRAY[") {
        normalized.push_str(before);
        normalized.push_str(" IN ");
        if let Some((inside, tail)) = after.split_once(']') {
            normalized.push_str(&inside.replace("::text", ""));
            rest = tail;
        } else {
            normalized.push_str(&after.replace("::text", ""));
            rest = "";
            break;
        }
    }
    normalized.push_str(rest);
    normalized
}

async fn sqlite_schema(pool: &SqlitePool) -> Schema {
    let tables: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name <> '_sqlx_migrations'",
    )
    .fetch_all(pool)
    .await
    .expect("tables");
    let mut schema = Schema::new();
    for (name, create) in tables {
        let mut table = Table {
            checks: create.matches("CHECK").count(),
            ..Table::default()
        };
        let columns: Vec<(String, String, bool, Option<String>, i64)> = sqlx::query_as(
            r#"SELECT name, upper(type), "notnull", dflt_value, pk FROM pragma_table_xinfo(?1)"#,
        )
        .bind(&name)
        .fetch_all(pool)
        .await
        .expect("columns");
        let one_key = columns.iter().filter(|column| column.4 > 0).count() == 1;
        for (column, kind, not_null, default, key) in columns {
            let generated = one_key && key > 0 && kind == "INTEGER";
            table.columns.insert(
                column,
                Column {
                    kind,
                    not_null: not_null || key > 0,
                    default,
                    key,
                    generated,
                },
            );
        }
        table.foreign_keys = sqlx::query_as(
            r#"SELECT "from", "table", "to", on_update, on_delete FROM pragma_foreign_key_list(?1)"#,
        )
        .bind(&name)
        .fetch_all(pool)
        .await
        .expect("foreign keys")
        .into_iter()
        .collect();
        // One without SQL belongs to a primary key.
        let indexes: Vec<(String, bool, String)> = sqlx::query_as(
            "SELECT i.name, i.\"unique\", m.sql FROM pragma_index_list(?1) AS i
             JOIN sqlite_master AS m ON m.type = 'index' AND m.name = i.name
             WHERE i.origin <> 'pk'",
        )
        .bind(&name)
        .fetch_all(pool)
        .await
        .expect("indexes");
        for (index, unique, create) in indexes {
            let columns: Vec<String> = sqlx::query_scalar(
                r#"SELECT CASE
                       WHEN name IS NULL THEN 'expression'
                       WHEN coll = 'NOCASE' THEN 'lower("' || name || '")'
                       ELSE '"' || name || '"' END || CASE "desc" WHEN 1 THEN ' DESC' ELSE '' END
                   FROM pragma_index_xinfo(?1) WHERE key = 1 ORDER BY seqno"#,
            )
            .bind(&index)
            .fetch_all(pool)
            .await
            .expect("index columns");
            // The one kind of expression in use; any other shows up as different.
            let columns = columns
                .into_iter()
                .map(|column| match column.as_str() {
                    "expression" if create.ends_with(r#"(lower("Name"))"#) => {
                        r#"lower("Name")"#.to_owned()
                    }
                    _ => column,
                })
                .collect();
            let filter = create.split_once("WHERE").map(|(_, sql)| condition(sql));
            table
                .indexes
                .insert(index_name(&index), (unique, columns, filter));
        }
        schema.insert(name, table);
    }
    schema
}

#[allow(clippy::too_many_lines)] // One query for each part of a table.
async fn postgres_schema(pool: &PgPool) -> Schema {
    #[derive(FromRow)]
    struct IndexRow {
        table: String,
        name: String,
        unique: bool,
        columns: Vec<String>,
        method: String,
        nulls_smallest: bool,
        filter: Option<String>,
    }
    #[derive(FromRow)]
    struct ColumnRow {
        table: String,
        name: String,
        kind: String,
        collation: Option<String>,
        not_null: bool,
        default: Option<String>,
        key: i64,
        generated: bool,
    }
    let mut schema = Schema::new();
    let columns: Vec<ColumnRow> = sqlx::query_as(
        r#"SELECT c.relname::text AS "table", a.attname::text AS name,
                  format_type(a.atttypid, a.atttypmod) AS kind,
                  l.collname::text AS collation, a.attnotnull AS not_null,
                  pg_get_expr(d.adbin, d.adrelid) AS "default",
                  coalesce(array_position(k.indkey::int2[], a.attnum) + 1, 0)::int8 AS key,
                  a.attidentity = 'd' AS generated
           FROM pg_class AS c
           JOIN pg_attribute AS a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
           LEFT JOIN pg_attrdef AS d ON d.adrelid = c.oid AND d.adnum = a.attnum
           LEFT JOIN pg_index AS k ON k.indrelid = c.oid AND k.indisprimary
           LEFT JOIN pg_collation AS l ON l.oid = a.attcollation
           WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind = 'r'
             AND c.relname <> '_sqlx_migrations'"#,
    )
    .fetch_all(pool)
    .await
    .expect("columns");
    for row in columns {
        let kind = match (row.kind.as_str(), row.collation.as_deref()) {
            ("bigint" | "integer" | "boolean", None) => "INTEGER".to_owned(),
            ("double precision", None) => "REAL".to_owned(),
            ("bytea", None) => "BLOB".to_owned(),
            ("text", Some("C")) => "TEXT".to_owned(),
            (kind, collation) => format!("{kind} {collation:?}"),
        };
        let default = row.default.map(|sql| match sql.as_str() {
            "false" => "0".to_owned(),
            "true" => "1".to_owned(),
            sql => {
                let sql = sql.trim_end_matches("::text");
                let sql = sql.strip_suffix("::integer").unwrap_or(sql);
                sql.strip_prefix('\'')
                    .and_then(|inner| inner.strip_suffix('\''))
                    .filter(|inner| inner.parse::<i64>().is_ok())
                    .map_or_else(|| sql.to_owned(), ToOwned::to_owned)
            }
        });
        schema.entry(row.table).or_default().columns.insert(
            row.name,
            Column {
                kind,
                not_null: row.not_null,
                default,
                key: row.key,
                generated: row.generated,
            },
        );
    }

    // Item deletion and re-keying defer them, so each must be deferrable.
    let foreign_keys: Vec<(String, String, String, String, String, String, bool)> = sqlx::query_as(
        "SELECT c.conrelid::regclass::text, a.attname::text, t.relname::text, f.attname::text,
                c.confupdtype::text, c.confdeltype::text,
                c.condeferrable AND NOT c.condeferred AND cardinality(c.conkey) = 1
         FROM pg_constraint AS c
         JOIN pg_class AS t ON t.oid = c.confrelid
         JOIN pg_attribute AS a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1]
         JOIN pg_attribute AS f ON f.attrelid = c.confrelid AND f.attnum = c.confkey[1]
         WHERE c.contype = 'f' AND c.connamespace = current_schema()::regnamespace",
    )
    .fetch_all(pool)
    .await
    .expect("foreign keys");
    let action = |code: String| match code.as_str() {
        "a" => "NO ACTION".to_owned(),
        "c" => "CASCADE".to_owned(),
        "n" => "SET NULL".to_owned(),
        _ => code,
    };
    for (table, column, target, target_column, update, delete, deferrable) in foreign_keys {
        let table = table.trim_matches('"');
        assert!(
            deferrable,
            "{table}.{column}: one column, DEFERRABLE INITIALLY IMMEDIATE"
        );
        schema
            .entry(table.to_owned())
            .or_default()
            .foreign_keys
            .insert((
                column,
                target,
                target_column,
                action(update),
                action(delete),
            ));
    }

    // `indoption` has bit 0 for DESC and bit 1 for NULLS FIRST.
    let indexes: Vec<IndexRow> = sqlx::query_as(
        "SELECT t.relname::text AS table, c.relname::text AS name, i.indisunique AS unique,
                ARRAY(SELECT pg_get_indexdef(i.indexrelid, n, false)
                             || CASE WHEN i.indoption[n - 1] & 1 = 1 THEN ' DESC' ELSE '' END
                      FROM generate_series(1, i.indnkeyatts) AS n ORDER BY n) AS columns,
                (SELECT amname::text FROM pg_am WHERE oid = c.relam) AS method,
                NOT EXISTS (SELECT 1 FROM unnest(i.indoption::int2[]) AS o WHERE o & 3 IN (0, 3))
                    AS nulls_smallest,
                pg_get_expr(i.indpred, i.indrelid) AS filter
         FROM pg_index AS i
         JOIN pg_class AS c ON c.oid = i.indexrelid
         JOIN pg_class AS t ON t.oid = i.indrelid
         WHERE NOT i.indisprimary AND c.relnamespace = current_schema()::regnamespace",
    )
    .fetch_all(pool)
    .await
    .expect("indexes");
    for index in indexes {
        let unordered = index.name == PATH_INDEX;
        let method = if unordered { "spgist" } else { "btree" };
        assert_eq!(index.method, method, "{}", index.name);
        assert!(
            unordered || index.nulls_smallest,
            "{}: NULLS FIRST, and NULLS LAST after a DESC, as SQLite sorts",
            index.name
        );
        let filter = index.filter.as_deref().map(condition);
        schema
            .entry(index.table)
            .or_default()
            .indexes
            .insert(index.name, (index.unique, index.columns, filter));
    }

    let checks: Vec<(String, i64)> = sqlx::query_as(
        "SELECT t.relname::text, count(*) FROM pg_constraint AS c
         JOIN pg_class AS t ON t.oid = c.conrelid
         WHERE c.contype = 'c' AND c.connamespace = current_schema()::regnamespace GROUP BY 1",
    )
    .fetch_all(pool)
    .await
    .expect("checks");
    for (table, count) in checks {
        schema.entry(table).or_default().checks = usize::try_from(count).expect("a count");
    }
    schema
}

/// What `postgres` has beyond the SQLite schema, taken out of it.
fn without_postgres_own(mut postgres: Schema) -> Schema {
    for name in ORDERED_BY_FERROFIN_SEQ {
        let table = postgres.get_mut(name).expect(name);
        let column = table.columns.remove("FerrofinSeq");
        assert_eq!(
            column,
            Some(Column {
                kind: "INTEGER".to_owned(),
                not_null: true,
                default: None,
                key: 0,
                generated: true,
            }),
            "{name}"
        );
        if name == "BaseItems" {
            let index = table.indexes.remove(FERROFIN_SEQ_INDEX);
            assert_eq!(
                index,
                Some((true, vec!["\"FerrofinSeq\"".to_owned()], None))
            );
        }
    }
    let programs = postgres
        .get_mut("FerrofinLiveTvPrograms")
        .expect("programs");
    let [title, genres] = live_tv_clean::COLUMNS;
    for (name, not_null) in [(title, true), (genres, false)] {
        assert_eq!(
            programs.columns.remove(name),
            Some(Column {
                kind: "TEXT".to_owned(),
                not_null,
                // None, so that a writer that forgets the title's fails.
                default: None,
                key: 0,
                generated: false,
            }),
            "{name}"
        );
    }
    postgres
}

/// PostgreSQL's index of the titles is not in it: no migration makes it, a start does,
/// where it may (`postgres_search_index.rs`).
#[tokio::test]
async fn both_databases_have_the_same_schema() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let postgres = without_postgres_own(postgres_schema(&database.connect().await.read).await);
    let sqlite = sqlite_test_db().await;
    // Adoption makes a table outside the migrations.
    sqlite
        .record_adoption("any")
        .await
        .expect("adoption's table");
    let sqlite = sqlite_schema(sqlite.sqlite_pool().expect("SQLite")).await;

    let names = |schema: &Schema| schema.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&postgres), names(&sqlite), "tables");
    for (name, table) in &sqlite {
        let other = &postgres[name];
        // One at a time: a whole table's difference is unreadable.
        for column in table.columns.keys().chain(other.columns.keys()) {
            assert_eq!(
                other.columns.get(column),
                table.columns.get(column),
                "{name}.{column}: PostgreSQL, SQLite"
            );
        }
        for index in table.indexes.keys().chain(other.indexes.keys()) {
            assert_eq!(
                other.indexes.get(index),
                table.indexes.get(index),
                "{index}: PostgreSQL, SQLite"
            );
        }
        assert_eq!(other, table, "{name}: PostgreSQL, SQLite");
    }
}

/// The tests' databases sort by a language unless a column says otherwise, so a
/// column or an expression that lacks its `COLLATE "C"` shows.
#[tokio::test]
async fn the_test_databases_sort_by_a_language() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let sorted = async |collate: &str| -> Vec<String> {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT x FROM (VALUES ('B'), ('a')) AS v(x) ORDER BY x {collate}"
        )))
        .fetch_all(&database.connect().await.read)
        .await
        .expect("sort")
    };
    assert_eq!(sorted("").await, ["a", "B"]);
    assert_eq!(sorted(r#"COLLATE "C""#).await, ["B", "a"]);
}

#[tokio::test]
async fn migrating_again_changes_nothing() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.create("").await;
    let pools = database.connect().await;
    let applied = async || -> Vec<(i64, String, bool)> {
        sqlx::query_as(
            "SELECT version, installed_on::text, success FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&pools.read)
        .await
        .expect("applied migrations")
    };
    // Two servers that start on one empty database at once: one waits.
    let (one, other) = tokio::join!(schema::migrate(&pools.write), schema::migrate(&pools.read));
    one.and(other).expect("migrate");
    let (first, before) = (applied().await, postgres_schema(&pools.read).await);
    let server = database.open().await;
    server.run_migrations().await.expect("migrate again");
    assert_eq!(applied().await, first);
    assert_eq!(postgres_schema(&pools.read).await, before);
    // The migrations' lock timeout stays off the pool's connection.
    let timeout: String = sqlx::query_scalar("SHOW lock_timeout")
        .fetch_one(&pools.write)
        .await
        .expect("lock_timeout");
    assert_eq!(timeout, "30s");
}

/// Both databases start with the rows of [`SEEDED_ROWS`], the same in every
/// column, and no other.
#[tokio::test]
async fn a_new_database_holds_only_the_seeded_rows() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let postgres = database.connect().await.read;
    let sqlite = sqlite_test_db().await;
    let sqlite = sqlite.sqlite_pool().expect("SQLite");
    // The mark of a Rust step that ran on it. A new PostgreSQL database has
    // nothing for that step to do.
    let marks =
        sqlx::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'normalized_usernames_icu_v1'"#)
            .execute(sqlite)
            .await
            .expect("take out the mark");
    assert_eq!(marks.rows_affected(), 1);

    let tables = sqlite_schema(sqlite).await;
    let mut held = [Vec::new(), Vec::new()];
    for table in tables.keys() {
        let count = format!("SELECT count(*) FROM \"{table}\"");
        let counts: [i64; 2] = [
            sqlx::query_scalar(AssertSqlSafe(count.as_str()))
                .fetch_one(&postgres)
                .await
                .expect("count"),
            sqlx::query_scalar(AssertSqlSafe(count.as_str()))
                .fetch_one(sqlite)
                .await
                .expect("count"),
        ];
        for (held, count) in held.iter_mut().zip(counts) {
            held.extend((0..count).map(|_| table.as_str()));
        }
    }
    let mut seeded = SEEDED_ROWS.map(|row| row.table);
    seeded.sort_unstable();
    assert_eq!(held, [seeded; 2], "PostgreSQL, SQLite");

    for SeededRow {
        table,
        key_column,
        key,
    } in SEEDED_ROWS
    {
        for column in tables[table].columns.keys() {
            let from = format!("FROM \"{table}\" WHERE \"{key_column}\" =");
            let ours: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT \"{column}\"::text {from} $1"
            )))
            .bind(key)
            .fetch_one(&postgres)
            .await
            .expect("a seeded row on PostgreSQL");
            let ours = ours.map(|value| match value.as_str() {
                "false" => "0".to_owned(),
                "true" => "1".to_owned(),
                _ => value,
            });
            let theirs: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT CAST(\"{column}\" AS TEXT) {from} ?1"
            )))
            .bind(key)
            .fetch_one(sqlite)
            .await
            .expect("a seeded row on SQLite");
            assert_eq!(ours, theirs, "{table}.{column}: PostgreSQL, SQLite");
        }
    }
}

/// A database that another program uses is left alone, one that uses sqlx too, and
/// the error says which setting names it. A table added beside Ferrofin's later is
/// the operator's.
#[tokio::test]
async fn a_database_with_foreign_tables_is_refused() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.create("").await;
    let pools = database.connect().await;
    for (statement, named) in [
        ("CREATE TABLE invoices (id BIGINT)", "`invoices`"),
        (
            "ALTER TABLE invoices RENAME TO _sqlx_migrations;
             ALTER TABLE _sqlx_migrations ADD version BIGINT, ADD description TEXT;
             INSERT INTO _sqlx_migrations VALUES (1, 1, 'initial')",
            "`_sqlx_migrations`",
        ),
        ("CREATE TABLE orders (id BIGINT)", "2 table(s)"),
    ] {
        sqlx::raw_sql(statement)
            .execute(&pools.write)
            .await
            .expect(statement);
        let error = schema::migrate(&pools.write)
            .await
            .expect_err("a foreign table")
            .to_string();
        assert!(
            error.contains(named) && error.contains("FERROFIN_DATABASE_NAME"),
            "{error}"
        );
    }
    let tables: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_tables WHERE schemaname = current_schema()")
            .fetch_one(&pools.read)
            .await
            .expect("count the tables");
    assert_eq!(tables, 2, "nothing was created");

    // What a baseline that failed leaves behind is not foreign.
    let failed = server.create("").await;
    let pools = failed.connect().await;
    let mut conn = pools.write.acquire().await.expect("a connection");
    conn.ensure_migrations_table("_sqlx_migrations")
        .await
        .expect("sqlx's table");
    drop(conn);
    schema::migrate(&pools.write)
        .await
        .expect("migrate after a failure");

    let ours = server.migrated().await;
    let pools = ours.connect().await;
    sqlx::query("CREATE TABLE invoices (id BIGINT)")
        .execute(&pools.write)
        .await
        .expect("a table beside Ferrofin's");
    schema::migrate(&pools.write).await.expect("migrate");
}
