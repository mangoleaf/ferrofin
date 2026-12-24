//! `UPDATE OR IGNORE`, which moves the rows of one id to another and leaves each
//! that the target already has a row for.
//!
//! SQLite skips a row whose change breaks a unique key, a `NOT NULL` or a
//! `CHECK`, and changes the others. PostgreSQL has no such `UPDATE`, so its text
//! asks first, behind `WHERE "k" = $2`:
//!
//! ```sql
//! AND CAST($1 AS TEXT) IS NOT NULL
//! AND NOT EXISTS (SELECT 1 FROM "T" AS other WHERE other."k" = $1
//!   AND other."k" <> "T"."k" AND other."rest" = "T"."rest")
//! ```
//!
//! with one `NOT EXISTS` for each unique key that holds the column. A NULL in the
//! rest of a key equals nothing, so it never collides, and with `<>` a row whose
//! id does not change is not in its own way: both as in SQLite. A foreign key
//! that breaks is an error on both. So is, on PostgreSQL alone, a row in the way
//! that another writer commits while the statement runs. No listed table has a
//! `CHECK`, so the text asks for none.
//!
//! All rows it moves have the same old id, so no two of them meet on one key. The
//! rows of several ids can, and SQLite then moves the one it comes to first (by
//! `rowid` in most of these tables), an order PostgreSQL has not. `"k" IN (?1, ?2)`
//! is refused for that.

use super::statement::Statement;
use super::token::Kind;

/// A table whose rows move from one id to another.
struct Moved {
    table: &'static str,
    /// The columns that hold such an id. Each is `NOT NULL`.
    ids: &'static [&'static str],
    /// Every unique key, the primary key among them.
    keys: &'static [&'static [&'static str]],
}

/// The tables an `UPDATE OR IGNORE` may name. The tests compare them with the
/// schema.
const MOVED: &[Moved] = &[
    Moved {
        table: "AncestorIds",
        ids: &["ItemId", "ParentItemId"],
        keys: &[&["ItemId", "ParentItemId"]],
    },
    Moved {
        table: "BaseItemImageInfos",
        ids: &["ItemId"],
        keys: &[&["Id"]],
    },
    Moved {
        table: "FerrofinIntroSkipperAnalyzedItems",
        ids: &["ItemId"],
        keys: &[&["ItemId", "Type"]],
    },
    Moved {
        table: "FerrofinIntroSkipperDisabledEpisodes",
        ids: &["SeasonId", "EpisodeId"],
        keys: &[&["SeasonId", "EpisodeId"]],
    },
    Moved {
        table: "FerrofinIntroSkipperSeasonOverrides",
        ids: &["SeasonId"],
        keys: &[&["SeasonId"]],
    },
    Moved {
        table: "FerrofinIntroSkipperSeasonStates",
        ids: &["SeasonId"],
        keys: &[&["SeasonId", "Type"]],
    },
    Moved {
        table: "FerrofinPlaylistShares",
        ids: &["PlaylistId"],
        keys: &[&["PlaylistId", "UserId"]],
    },
    Moved {
        table: "FerrofinPlaylists",
        ids: &["PlaylistId"],
        keys: &[&["PlaylistId"]],
    },
    Moved {
        table: "LinkedChildren",
        ids: &["ParentId", "ChildId"],
        keys: &[&["ParentId", "SortOrder"]],
    },
    Moved {
        table: "MediaSegments",
        ids: &["ItemId"],
        keys: &[&["Id"]],
    },
    Moved {
        table: "PeopleBaseItemMap",
        ids: &["PeopleId"],
        keys: &[&["ItemId", "PeopleId", "Role"]],
    },
    Moved {
        table: "TrickplayInfos",
        ids: &["ItemId"],
        keys: &[&["ItemId", "Width"]],
    },
    Moved {
        table: "UserData",
        ids: &["ItemId"],
        keys: &[&["ItemId", "UserId", "CustomDataKey"]],
    },
];

/// Writes `UPDATE OR IGNORE "T" SET "k" = ?1 WHERE "k" = ?2` as an `UPDATE` that
/// asks for the rows in the way. Any other form of `UPDATE OR …` is refused, and
/// so is a table or a column [`MOVED`] does not list.
pub(super) fn update_or_ignore(statement: &mut Statement<'_>) -> Result<(), String> {
    let Some(update) = (0..statement.len())
        .find(|&at| statement.word(at, "UPDATE") && statement.word(at + 1, "OR"))
    else {
        return Ok(());
    };
    let action = statement.text(update + 2).to_uppercase();
    if action != "IGNORE" {
        return Err(format!("UPDATE OR {action}"));
    }
    // 0 to 2 are `UPDATE OR IGNORE`, 3 the table, 4 to 7 `SET "k" = ?1` and 8 to
    // 11 `WHERE "k" = ?2`.
    if update == 0 && statement.word(10, "IN") {
        return Err(
            "an UPDATE OR IGNORE of several ids, whose rows can meet on one key: \
             move one id at a time"
                .to_owned(),
        );
    }
    let is_the_form = update == 0
        && statement.len() == 12
        && statement.word(4, "SET")
        && statement.symbol(6, "=")
        && statement.word(8, "WHERE")
        && statement.name(9) == statement.name(5)
        && statement.symbol(10, "=")
        && statement.is(11, Kind::Placeholder);
    let names = statement.name(3).zip(statement.name(5));
    let number = statement
        .text(7)
        .strip_prefix('?')
        .filter(|number| !number.is_empty());
    let (true, Some((table, id)), Some(to)) = (is_the_form, names, number) else {
        return Err("an UPDATE OR IGNORE that is not SET \"k\" = ?1 WHERE \"k\" = ?2".to_owned());
    };
    let keys = MOVED
        .iter()
        .find(|moved| moved.table == table && moved.ids.contains(&id))
        .ok_or_else(|| {
            format!(
                "UPDATE OR IGNORE of \"{table}\".\"{id}\", which update_or_ignore.rs does not list"
            )
        })?
        .keys;
    let conditions = format!(" AND {}", asks(table, id, to, keys));
    statement.drop(1..3);
    statement.wrap(8..12, "", &conditions);
    Ok(())
}

/// What a row of `table` has to meet to move: the new value of its column `id`,
/// placeholder number `to`, is not NULL, and no other row has that value with the
/// same rest of one of `keys`. A key without `id` cannot be in the way.
///
/// The `CAST` is there because PostgreSQL finds no type for a bare
/// `$1 IS NOT NULL`.
fn asks(table: &str, id: &str, to: &str, keys: &[&[&str]]) -> String {
    let mut conditions = vec![format!("CAST(${to} AS TEXT) IS NOT NULL")];
    for key in keys.iter().filter(|key| key.contains(&id)) {
        let mut in_the_way = vec![
            format!(r#"other."{id}" = ${to}"#),
            format!(r#"other."{id}" <> "{table}"."{id}""#),
        ];
        let rest = key.iter().filter(|&&column| column != id);
        in_the_way.extend(rest.map(|column| format!(r#"other."{column}" = "{table}"."{column}""#)));
        conditions.push(format!(
            r#"NOT EXISTS (SELECT 1 FROM "{table}" AS other WHERE {})"#,
            in_the_way.join(" AND ")
        ));
    }
    conditions.join(" AND ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rstest::rstest;
    use sqlx::{AssertSqlSafe, Row as _, SqlitePool};

    use super::super::{names, render};
    use super::{MOVED, Moved, asks};
    use crate::Database;

    #[rstest]
    #[case(
        r#"UPDATE OR IGNORE "AncestorIds" SET "ItemId" = ?2 WHERE "ItemId" = ?1"#,
        r#"UPDATE "AncestorIds" SET "ItemId" = $2 WHERE "ItemId" = $1 AND CAST($2 AS TEXT) IS NOT NULL AND NOT EXISTS (SELECT 1 FROM "AncestorIds" AS other WHERE other."ItemId" = $2 AND other."ItemId" <> "AncestorIds"."ItemId" AND other."ParentItemId" = "AncestorIds"."ParentItemId")"#
    )]
    #[case(
        r#"UPDATE OR IGNORE "FerrofinPlaylists" SET "PlaylistId" = ?1 WHERE "PlaylistId" = ?2"#,
        r#"UPDATE "FerrofinPlaylists" SET "PlaylistId" = $1 WHERE "PlaylistId" = $2 AND CAST($1 AS TEXT) IS NOT NULL AND NOT EXISTS (SELECT 1 FROM "FerrofinPlaylists" AS other WHERE other."PlaylistId" = $1 AND other."PlaylistId" <> "FerrofinPlaylists"."PlaylistId")"#
    )]
    #[case(
        r#"UPDATE OR IGNORE "PeopleBaseItemMap" SET "PeopleId" = ?1 WHERE "PeopleId" = ?2"#,
        r#"UPDATE "PeopleBaseItemMap" SET "PeopleId" = $1 WHERE "PeopleId" = $2 AND CAST($1 AS TEXT) IS NOT NULL AND NOT EXISTS (SELECT 1 FROM "PeopleBaseItemMap" AS other WHERE other."PeopleId" = $1 AND other."PeopleId" <> "PeopleBaseItemMap"."PeopleId" AND other."ItemId" = "PeopleBaseItemMap"."ItemId" AND other."Role" = "PeopleBaseItemMap"."Role")"#
    )]
    // In no unique key.
    #[case(
        r#"UPDATE OR IGNORE "LinkedChildren" SET "ChildId" = ?1 WHERE "ChildId" = ?2"#,
        r#"UPDATE "LinkedChildren" SET "ChildId" = $1 WHERE "ChildId" = $2 AND CAST($1 AS TEXT) IS NOT NULL"#
    )]
    fn a_row_in_the_way_is_asked_for(#[case] sqlite: &str, #[case] postgres: &str) {
        assert_eq!(render(sqlite).as_deref(), Ok(postgres));
    }

    #[rstest]
    #[case(
        r#"UPDATE OR REPLACE "UserData" SET "ItemId" = ?1 WHERE "ItemId" = ?2"#,
        "UPDATE OR REPLACE"
    )]
    #[case(
        r#"UPDATE OR IGNORE "UserData" SET "ItemId" = ?3 WHERE "ItemId" IN (?1, ?2)"#,
        "an UPDATE OR IGNORE of several ids, whose rows can meet on one key: move one id at a time"
    )]
    #[case(
        r#"UPDATE OR IGNORE "Users" SET "Id" = ?1 WHERE "Id" = ?2"#,
        "UPDATE OR IGNORE of \"Users\".\"Id\", which update_or_ignore.rs does not list"
    )]
    #[case(
        r#"UPDATE OR IGNORE "UserData" SET "UserId" = ?1 WHERE "UserId" = ?2"#,
        "UPDATE OR IGNORE of \"UserData\".\"UserId\", which update_or_ignore.rs does not list"
    )]
    fn another_action_or_table_is_refused(#[case] sql: &str, #[case] cause: &str) {
        assert_eq!(render(sql).expect_err(sql).cause, cause);
    }

    #[rstest]
    #[case(r#"UPDATE OR IGNORE "UserData" SET "ItemId" = ?1"#)]
    #[case(r#"UPDATE OR IGNORE "UserData" SET "ItemId" = ?1 WHERE "UserId" = ?2"#)]
    #[case(r#"UPDATE OR IGNORE "UserData" SET "ItemId" = ? WHERE "ItemId" = ?"#)]
    #[case(r#"UPDATE OR IGNORE "UserData" SET "ItemId" = "UserId" WHERE "ItemId" = ?2"#)]
    #[case(r#"UPDATE OR IGNORE "UserData" SET "ItemId" = ?1 WHERE "ItemId" = ?2 OR 1"#)]
    #[case(r#"UPDATE OR IGNORE "UserData" SET "ItemId" = ?1, "UserId" = ?3 WHERE "ItemId" = ?2"#)]
    #[case(r#"UPDATE OR IGNORE "UserData" AS u SET "ItemId" = ?1 WHERE "ItemId" = ?2"#)]
    #[case(r#"UPDATE OR IGNORE "UserData" SET "ItemId" = ?1 WHERE "ItemId" = ?2 AND 1 IN (1)"#)]
    #[case("UPDATE OR IGNORE")]
    fn another_form_is_refused(#[case] sql: &str) {
        assert_eq!(
            render(sql).expect_err(sql).cause,
            "an UPDATE OR IGNORE that is not SET \"k\" = ?1 WHERE \"k\" = ?2"
        );
    }

    async fn migrated() -> SqlitePool {
        let db = Database::connect_in_memory().await.expect("connect");
        db.run_migrations().await.expect("migrate");
        db.sqlite_pool().expect("SQLite").clone()
    }

    fn sorted(key: &[&str]) -> String {
        let mut key = key.to_vec();
        key.sort_unstable();
        key.join(",")
    }

    /// A migration that adds a unique key to one of these tables fails here until
    /// [`MOVED`] has it. One that adds a partial key or a `CHECK`, or lets an id be
    /// NULL, fails here too: the rule knows none of them.
    #[tokio::test]
    async fn every_unique_key_of_the_schema_is_listed() {
        let pool = migrated().await;
        for Moved { table, ids, keys } in MOVED {
            let stored: Vec<String> = sqlx::query_scalar(
                r#"SELECT (SELECT group_concat(c, ',') FROM (
                       SELECT coalesce(name, '?') AS c FROM pragma_index_info(i.name) ORDER BY c))
                       || iif(i.partial, ' partial', '')
                   FROM pragma_index_list(?1) AS i WHERE i."unique"
                   UNION
                   SELECT group_concat(name, ',') FROM (
                       SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY name)"#,
            )
            .bind(table)
            .fetch_all(&pool)
            .await
            .expect("keys");
            let listed: BTreeSet<String> = keys.iter().map(|key| sorted(key)).collect();
            assert_eq!(
                stored.into_iter().collect::<BTreeSet<_>>(),
                listed,
                "{table}"
            );

            let sql: String = sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = ?1")
                .bind(table)
                .fetch_one(&pool)
                .await
                .expect("table");
            assert!(!sql.to_uppercase().contains("CHECK"), "{sql}");
            for id in *ids {
                let not_null: bool = sqlx::query_scalar(
                    r#"SELECT "notnull" FROM pragma_table_info(?1) WHERE name = ?2"#,
                )
                .bind(table)
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("column");
                assert!(not_null, "{table}.{id}");
            }
        }
    }

    /// A merge of two items (`item_persistence_service.rs`, `merge_one`) finds the
    /// columns that refer to `BaseItems` in the schema and moves each but an
    /// `"ItemId"` whose rows go with the item, so a new one needs an entry. So does
    /// one of `REKEY_LOOSE_REFERENCES`, which this test does not see.
    #[tokio::test]
    async fn every_reference_a_merge_moves_is_listed() {
        let references: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT m.name, p."from" FROM sqlite_master AS m
               JOIN pragma_foreign_key_list(m.name) AS p
               WHERE m.type = 'table' AND p."table" = 'BaseItems'
                 AND (p."from" <> 'ItemId' OR p.on_delete <> 'CASCADE')
                 AND m.name <> 'BaseItems'"#,
        )
        .fetch_all(&migrated().await)
        .await
        .expect("references");
        // The query still finds them.
        assert_ne!(references.len(), 0);
        for (table, id) in &references {
            let listed = MOVED
                .iter()
                .any(|moved| moved.table == table && moved.ids.contains(&id.as_str()));
            assert!(listed, "{table}.{id}");
        }
    }

    /// A row to insert: its id, the numbers in the other columns of the id's key,
    /// and one no other row has. Where that one is even, every column that may be
    /// NULL is.
    type Seed = (&'static str, [usize; 2], usize);

    /// The `INSERT` of one row, for SQLite.
    async fn insert_statement(
        pool: &SqlitePool,
        moved: &Moved,
        id: &str,
        (own, rest, unique): Seed,
    ) -> String {
        let columns: Vec<(String, String, bool)> =
            sqlx::query_as(r#"SELECT name, type, "notnull" FROM pragma_table_info(?1)"#)
                .bind(moved.table)
                .fetch_all(pool)
                .await
                .expect("columns");
        let key = moved.keys.iter().find(|key| key.contains(&id));
        let others: Vec<&str> = key
            .into_iter()
            .flat_map(|key| key.iter().copied())
            .filter(|&column| column != id)
            .collect();
        let in_a_key = |column: &str| moved.keys.iter().any(|key| key.contains(&column));
        let values = columns.iter().map(|(column, kind, not_null)| {
            let number = if let Some(at) = others.iter().position(|&other| other == column) {
                rest[at]
            } else if names::is_boolean_column(Some(moved.table), column) == Some(true) {
                unique % 2
            } else {
                unique
            };
            if column == id {
                format!("'{own}'")
            } else if !not_null && !in_a_key(column) && unique % 2 == 0 {
                "NULL".to_owned()
            } else if kind == "TEXT" {
                format!("'{column} {number}'")
            } else {
                number.to_string()
            }
        });
        let list = |items: Vec<String>| items.join(", ");
        format!(
            "INSERT INTO \"{}\" ({}) VALUES ({})",
            moved.table,
            list(
                columns
                    .iter()
                    .map(|(name, ..)| format!("\"{name}\""))
                    .collect()
            ),
            list(values.collect())
        )
    }

    /// How many rows `update` changed among `seeds`, and every row it left.
    async fn after(
        pool: &SqlitePool,
        table: &str,
        seeds: &[String],
        update: &str,
        (to, from): (Option<&str>, &str),
    ) -> (u64, Vec<Vec<u8>>) {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.expect("begin");
        sqlx::query("PRAGMA defer_foreign_keys = ON")
            .execute(&mut *tx)
            .await
            .expect("defer");
        for seed in seeds {
            sqlx::query(AssertSqlSafe(seed.as_str()))
                .execute(&mut *tx)
                .await
                .expect(seed);
        }
        let changed = sqlx::query(AssertSqlSafe(update))
            .bind(to)
            .bind(from)
            .execute(&mut *tx)
            .await
            .expect(update)
            .rows_affected();
        let mut rows: Vec<Vec<u8>> = Vec::new();
        for row in sqlx::query(AssertSqlSafe(format!("SELECT * FROM \"{table}\"")))
            .fetch_all(&mut *tx)
            .await
            .expect("rows")
        {
            let mut cells = Vec::new();
            for at in 0..row.len() {
                let cell: Option<Vec<u8>> = row.try_get_unchecked(at).expect("cell");
                cells.extend(cell.unwrap_or_else(|| b"NULL".to_vec()));
                cells.push(b'|');
            }
            rows.push(cells);
        }
        rows.sort_unstable();
        tx.rollback().await.expect("roll back");
        (changed, rows)
    }

    /// PostgreSQL's text is one SQLite runs too, so SQLite itself says whether it
    /// leaves the rows `OR IGNORE` does.
    #[tokio::test]
    async fn the_text_leaves_the_rows_sqlite_does() {
        let pool = migrated().await;
        for moved in MOVED {
            for id in moved.ids {
                let table = moved.table;
                let key = moved.keys.iter().find(|key| key.contains(id));
                let mut seeds: Vec<Seed> = vec![
                    ("old", [1, 1], 1),
                    ("old", [2, 2], 2),
                    ("old", [3, 3], 3),
                    ("new", [1, 1], 4),
                    // Each has one of the two numbers of an old row.
                    ("new", [2, 9], 5),
                    ("new", [9, 3], 6),
                    ("third", [1, 1], 7),
                    ("third", [2, 2], 8),
                ];
                if key.is_some_and(|key| key.len() == 1) {
                    seeds.retain(|&(_, rest, _)| rest == [1, 1]);
                }
                let of_old = seeds.iter().filter(|(own, ..)| *own == "old").count() as u64;
                let in_the_way = match key.map(|key| key.len()) {
                    None => 0,
                    // The first of the two numbers is all there is.
                    Some(2) => 2,
                    Some(_) => 1,
                };
                let mut rows = Vec::new();
                for seed in &seeds {
                    rows.push(insert_statement(&pool, moved, id, *seed).await);
                }
                let free: Vec<String> = seeds
                    .iter()
                    .zip(&rows)
                    .filter(|((own, ..), _)| *own != "new")
                    .map(|(_, row)| row.clone())
                    .collect();

                let update =
                    format!(r#"UPDATE OR IGNORE "{table}" SET "{id}" = ?1 WHERE "{id}" = ?2"#);
                let rendered = render(&update).expect("renders");
                for (seeds, ids, moves) in [
                    (&rows, (Some("new"), "old"), of_old - in_the_way),
                    (&free, (Some("new"), "old"), of_old),
                    (&rows, (Some("old"), "old"), of_old),
                    (&rows, (Some("new"), "absent"), 0),
                    (&rows, (None, "old"), 0),
                ] {
                    let sqlite = after(&pool, table, seeds, &update, ids).await;
                    assert_eq!(sqlite.0, moves, "{table}.{id} {ids:?}");
                    let postgres = after(&pool, table, seeds, &rendered, ids).await;
                    assert_eq!(postgres, sqlite, "{table}.{id} {ids:?}");
                }
            }
        }
    }

    /// No table here has two keys on one column, or a key that may be NULL. The
    /// rule would do for both.
    #[tokio::test]
    async fn any_key_can_be_in_the_way_and_a_null_never_is() {
        let pool = migrated().await;
        sqlx::query("CREATE TABLE t (id TEXT NOT NULL, a, b, UNIQUE (id, a), UNIQUE (b, id))")
            .execute(&pool)
            .await
            .expect("table");
        let seeds: Vec<String> = [
            // In the way of the row with its `a`, and of the one with its `b`.
            "'new', 1, 11",
            "'new', 9, 15",
            "'new', NULL, NULL",
            "'old', 1, 12",
            "'old', 2, 11",
            "'old', 3, 13",
            "'old', NULL, NULL",
            "'old', NULL, 15",
            "'old', NULL, 14",
        ]
        .map(|row| format!("INSERT INTO t (id, a, b) VALUES ({row})"))
        .to_vec();
        let ids = (Some("new"), "old");
        let update = "UPDATE OR IGNORE t SET id = ?1 WHERE id = ?2";
        let sqlite = after(&pool, "t", &seeds, update, ids).await;
        assert_eq!(sqlite.0, 3);
        let conditions = asks("t", "id", "1", &[&["id", "a"], &["b", "id"]]);
        let update = format!("UPDATE t SET id = $1 WHERE id = $2 AND {conditions}");
        assert_eq!(after(&pool, "t", &seeds, &update, ids).await, sqlite);
    }
}
