//! Reads whole rows, to compare what two databases hold.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use sqlx::{Column as _, Row as _, TypeInfo as _, ValueRef as _};

use crate::Database;
use crate::sql::{self, Row};
use crate::store::datetime_to_db;
use crate::test_support::writes::tables;

/// One row: its values by column.
type Cells = BTreeMap<String, String>;

/// Every row of every table, by table.
pub type Rows = BTreeMap<String, Vec<Cells>>;

/// The columns of an sqlx row that the application writes, by name.
macro_rules! cells {
    ($row:expr) => {
        $row.columns()
            .iter()
            .filter(|column| column.name() != "FerrofinSeq")
            .map(|column| {
                let at = column.ordinal();
                let value = $row.try_get_raw(at).expect("a column");
                let text = if value.is_null() {
                    "NULL".to_owned()
                } else {
                    match value.type_info().name() {
                        "INTEGER" | "INT8" => format!("{:?}", $row.get::<i64, _>(at)),
                        "INT4" => format!("{:?}", $row.get::<i32, _>(at)),
                        "BOOL" => format!("{:?}", i32::from($row.get::<bool, _>(at))),
                        "REAL" | "FLOAT8" => format!("{:?}", $row.get::<f64, _>(at)),
                        "TEXT" => format!("{:?}", $row.get::<String, _>(at)),
                        "BLOB" | "BYTEA" => format!("{:?}", $row.get::<Vec<u8>, _>(at)),
                        other => panic!("{} is {other}", column.name()),
                    }
                };
                (column.name().to_owned(), text)
            })
            .collect()
    };
}

/// The rows `select` reads, sorted, each value by its column's name and written
/// as Rust writes it: the number `1` is not the text `"1"`, nor `NULL` the empty
/// text. A flag is `0` or `1` on both databases. Left out is `FerrofinSeq`, the
/// column that only PostgreSQL's schema has. Two columns of one name read as the
/// last of them.
///
/// # Panics
/// When the statement fails, or a column has a type no table of the schema uses.
pub async fn sorted_rows(db: &Database, select: &'static str) -> Vec<BTreeMap<String, String>> {
    let mut rows: Vec<BTreeMap<String, String>> = sql::query(select)
        .fetch_all(db.pool())
        .await
        .expect(select)
        .iter()
        .map(|row| match row {
            Row::Sqlite(row) => cells!(row),
            Row::Postgres(row) => cells!(row),
        })
        .collect();
    rows.sort_unstable();
    rows
}

/// The rows of every table, without the ids and times that differ from run to
/// run: an id the server draws at random reads as what its row is, and a time
/// after the first of `steps` as the step it falls in. Where rows are read in
/// the order they were inserted, `Place` says it.
///
/// # Panics
/// As [`sorted_rows`].
pub async fn every_row(db: &Database, steps: &[DateTime<Utc>]) -> Rows {
    let steps: Vec<String> = steps
        .iter()
        .map(|start| format!("{:?}", datetime_to_db(*start)))
        .collect();
    let mut all = Rows::new();
    for table in tables(db).await {
        if table == "_sqlx_migrations" {
            continue;
        }
        let place = match table.as_str() {
            "BaseItems" | "BaseItemImageInfos" | "FerrofinPlaylistShares" => {
                r#", ROW_NUMBER() OVER (ORDER BY rowid) AS "Place""#
            }
            _ => "",
        };
        // Leaked: `sorted_rows` takes a constant, and the test ends soon.
        let select = format!(r#"SELECT *{place} FROM "{table}""#).leak();
        let rows = sorted_rows(db, select).await;
        all.insert(table, rows);
    }
    let drawn: BTreeMap<String, String> = all["ItemValues"]
        .iter()
        .map(|row| {
            let label = format!("value {} {}", row["Type"], row["Value"]);
            (row["ItemValueId"].clone(), label)
        })
        .chain(all["Peoples"].iter().map(|row| {
            let label = format!("person {} {}", row["PersonType"], row["Name"]);
            (row["Id"].clone(), label)
        }))
        .chain(all["BaseItemImageInfos"].iter().map(|row| {
            let label = format!("image {} {}", row["ItemId"], row["Path"]);
            (row["Id"].clone(), label)
        }))
        .chain(all["FerrofinStaleContainerFiles"].iter().map(|row| {
            let label = format!("change of {}", row["ItemId"]);
            (row["Change"].clone(), label)
        }))
        .collect();
    let snapshots: BTreeMap<String, String> = all["FerrofinUserDataRetentionSnapshots"]
        .iter()
        .map(|row| {
            let label = format!(
                "{} {} {}",
                row["ItemId"], row["UserId"], row["CustomDataKey"]
            );
            (row["SnapshotId"].clone(), label)
        })
        .collect();
    for rows in all.values_mut() {
        for row in rows.iter_mut() {
            for (column, value) in row {
                if column == "SnapshotId" {
                    value.clone_from(&snapshots[value.as_str()]);
                } else if let Some(label) = drawn.get(value.as_str()) {
                    value.clone_from(label);
                } else if column.contains("Date") && *value != "NULL" {
                    let step = steps.iter().filter(|start| *value >= **start).count();
                    if step > 0 {
                        *value = format!("in step {step}");
                    }
                }
            }
        }
        rows.sort_unstable();
    }
    all
}

/// Every value that differs between `left` and `right`, one line each.
#[must_use]
pub fn differences(left: &Rows, right: &Rows) -> Vec<String> {
    fn only<'a>(rows: &'a [Cells], others: &[Cells]) -> Vec<&'a Cells> {
        rows.iter().filter(|row| !others.contains(row)).collect()
    }
    let mut found = Vec::new();
    let mut tables: Vec<&String> = left.keys().chain(right.keys()).collect();
    tables.sort_unstable();
    tables.dedup();
    let none = Vec::new();
    for table in tables {
        let (left, right) = (
            left.get(table).unwrap_or(&none),
            right.get(table).unwrap_or(&none),
        );
        if left.len() != right.len() {
            found.push(format!(
                "{table}, {} rows and {}: {:#?}\n is not {:#?}",
                left.len(),
                right.len(),
                only(left, right),
                only(right, left)
            ));
            continue;
        }
        for (left, right) in left.iter().zip(right) {
            let id = left.get("Id").or_else(|| left.get("ItemId"));
            let name = left.get("Name");
            let columns: BTreeSet<&String> = left.keys().chain(right.keys()).collect();
            for column in columns {
                let (left, right) = (left.get(column), right.get(column));
                if left != right {
                    found.push(format!(
                        "{table} {id:?} {name:?} {column}: {left:?} is not {right:?}"
                    ));
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::sorted_rows;
    use crate::{Database, sql};

    /// Writes one value of each kind into the one item of a new database, and
    /// reads the item back.
    async fn assert_values(db: &Database) {
        sql::query(
            r#"UPDATE "BaseItems" SET "RunTimeTicks" = 5000000000, "Audio" = 1,
                 "CommunityRating" = 0.5, "CriticRating" = 1, "IsFolder" = TRUE,
                 "IsMovie" = FALSE, "Name" = '1', "Overview" = '', "Tagline" = NULL"#,
        )
        .execute(db.writer())
        .await
        .expect("write");
        let rows = sorted_rows(db, r#"SELECT * FROM "BaseItems""#).await;
        let [item] = &rows[..] else {
            panic!("{} items", rows.len());
        };
        for (column, value) in [
            ("RunTimeTicks", "5000000000"),
            ("Audio", "1"),
            ("CommunityRating", "0.5"),
            ("CriticRating", "1.0"),
            ("IsFolder", "1"),
            ("IsMovie", "0"),
            ("Name", r#""1""#),
            ("Overview", r#""""#),
            ("Tagline", "NULL"),
        ] {
            assert_eq!(item[column], value, "{column}");
        }
        assert!(!item.contains_key("FerrofinSeq"));
    }

    #[test]
    fn a_difference_names_its_table_row_and_column() {
        let row = |name: &str| -> super::Cells {
            [("Id", "1"), ("Name", name)]
                .map(|(column, value)| (column.to_owned(), value.to_owned()))
                .into()
        };
        let table = |names: &[&str]| -> super::Rows {
            [("t".to_owned(), names.iter().map(|name| row(name)).collect())].into()
        };
        let differ = |left: &[&str], right: &[&str]| {
            super::differences(&table(left), &table(right)).join("\n")
        };
        assert_eq!(differ(&["a"], &["a"]), "");
        assert_eq!(
            differ(&["a"], &["b"]),
            r#"t Some("1") Some("a") Name: Some("a") is not Some("b")"#
        );
        let one_more = differ(&["a", "b"], &["a"]);
        assert!(one_more.starts_with("t, 2 rows and 1: "), "{one_more}");
        assert!(one_more.contains(r#""Name": "b""#), "{one_more}");
        assert!(!one_more.contains(r#""Name": "a""#), "{one_more}");
        let no_table = super::differences(&table(&["a"]), &super::Rows::new());
        assert_eq!(no_table.len(), 1, "{no_table:?}");
    }

    #[tokio::test]
    async fn sqlite_keeps_each_value_with_its_type() {
        assert_values(&crate::test_support::sqlite_test_db().await).await;
    }

    mod postgres {
        use crate::test_support::postgres::TestServer;

        #[tokio::test]
        async fn a_row_reads_as_it_does_from_sqlite() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            super::assert_values(&server.migrated().await.open().await).await;
        }
    }
}
