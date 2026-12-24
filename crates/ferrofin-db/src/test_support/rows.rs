//! Reads whole rows, to compare what two databases hold.

use std::collections::BTreeMap;

use sqlx::{Column as _, Row as _, TypeInfo as _, ValueRef as _};

use crate::Database;
use crate::sql::{self, Row};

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
