//! The tables a copy goes over, as the PostgreSQL side describes them: SQLite
//! does not say which numbers are booleans, or which are 32 bits wide.

use std::collections::BTreeSet;

use sqlx::PgConnection;

use super::refused;
use crate::export::drop_objects::quoted;
use crate::sql::{BindKind, BindValue};
use crate::{Result, live_tv_clean};

/// PostgreSQL's insertion order of a table whose rows are read in that order.
/// On SQLite it is the table's `rowid`.
pub(super) const SEQ: &str = "FerrofinSeq";

/// A column of a [`Table`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    /// Its name; [`SEQ`] stands for SQLite's `rowid`.
    pub(super) name: String,
    /// What it stores.
    pub(super) kind: BindKind,
    /// Whether the database numbers new rows in it.
    pub(super) identity: bool,
}

/// A table of a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    /// Its name.
    pub(crate) name: String,
    /// Its columns, every row's values in this order.
    pub(super) columns: Vec<Column>,
    /// The primary key's columns, by their place in `columns`.
    key: Vec<usize>,
    /// Each btree index, by name, with the columns it is built from.
    pub(super) indexes: Vec<(String, Vec<usize>)>,
    /// The foreign keys to the table itself. They are checked once it is
    /// loaded, since a row can come before the one it names.
    pub(super) self_references: Vec<String>,
}

impl Table {
    /// Whether the order of its rows matters.
    pub(super) fn ordered(&self) -> bool {
        self.columns.iter().any(|column| column.name == SEQ)
    }

    /// Whether PostgreSQL's table has [`live_tv_clean::COLUMNS`] too. They are not
    /// in `columns`: what goes there computes them, and SQLite has none.
    pub(super) fn has_clean_columns(&self) -> bool {
        self.name == "FerrofinLiveTvPrograms"
    }

    /// The values of [`live_tv_clean::COLUMNS`] for `row`.
    pub(super) fn clean(&self, row: &[BindValue<'_>]) -> [BindValue<'static>; 2] {
        let text = |name: &str| {
            let at = self.columns.iter().position(|column| column.name == name)?;
            match &row[at] {
                BindValue::Text(text) => Some(&**text),
                _ => None,
            }
        };
        let title = text("Title").unwrap_or_default();
        let (title, genres) = live_tv_clean::clean_program(title, text("Genres"));
        let null = BindValue::Null(BindKind::Text);
        [
            BindValue::Text(title.into()),
            genres.map_or(null, |genres| BindValue::Text(genres.into())),
        ]
    }

    /// Its columns, as `name` spells each.
    pub(super) fn list(&self, name: impl Fn(&Column) -> String) -> String {
        let names: Vec<String> = self.columns.iter().map(name).collect();
        names.join(", ")
    }

    /// `row` for a message: the primary key's columns and values.
    pub(super) fn row(&self, row: &[BindValue<'_>]) -> String {
        /// The longest text of a key that is worth reading.
        const READABLE: usize = 100;
        if self.key.is_empty() {
            return "a row (the table has no key)".to_owned();
        }
        let parts: Vec<String> = self
            .key
            .iter()
            .map(|&at| {
                let value = match &row[at] {
                    BindValue::Null(_) => "NULL".to_owned(),
                    BindValue::Bool(flag) => flag.to_string(),
                    BindValue::I32(number) => number.to_string(),
                    BindValue::I64(number) => number.to_string(),
                    BindValue::F64(number) => number.to_string(),
                    BindValue::Text(text) => {
                        let cut: String = text.chars().take(READABLE).collect();
                        let more = if cut.len() < text.len() { "…" } else { "" };
                        format!("{cut:?}{more}")
                    }
                    BindValue::Bytes(bytes) => format!("{} bytes", bytes.len()),
                };
                format!("{} {value}", self.columns[at].name)
            })
            .collect();
        format!("the row with {}", parts.join(", "))
    }

    /// The columns at `places` for a message.
    pub(super) fn named(&self, places: &[usize]) -> String {
        let names: Vec<&str> = places
            .iter()
            .map(|&at| self.columns[at].name.as_str())
            .collect();
        names.join(", ")
    }
}

/// The tables called `names` in the schema `conn` works in, each after the
/// tables its foreign keys name.
pub(super) async fn read(conn: &mut PgConnection, names: &BTreeSet<String>) -> Result<Vec<Table>> {
    let columns: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT t.relname::text, a.attname::text, format_type(a.atttypid, NULL),
                a.attidentity <> ''
         FROM pg_class AS t
         JOIN pg_namespace AS n ON n.oid = t.relnamespace AND n.nspname = current_schema()
         JOIN pg_attribute AS a ON a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped
         WHERE t.relkind = 'r'
         ORDER BY t.relname, a.attnum",
    )
    .fetch_all(&mut *conn)
    .await?;
    // A key's or an index's columns. One on an expression does not list what it
    // reads, but depends on it (the columns of its `WHERE` too, so an entry can
    // be taken for longer than it is). Only the btree indexes: the one on an
    // item's path is of another kind and takes any length.
    let indexes: Vec<(String, String, bool, String)> = sqlx::query_as(
        "SELECT t.relname::text, x.relname::text, i.indisprimary, a.attname::text
         FROM pg_index AS i
         JOIN pg_class AS t ON t.oid = i.indrelid
         JOIN pg_class AS x ON x.oid = i.indexrelid
         JOIN pg_am AS m ON m.oid = x.relam AND m.amname = 'btree'
         JOIN pg_namespace AS n ON n.oid = t.relnamespace AND n.nspname = current_schema()
         JOIN pg_attribute AS a ON a.attrelid = t.oid AND a.attnum > 0
         WHERE a.attnum = ANY (i.indkey::int2[])
            OR (0 = ANY (i.indkey::int2[]) AND EXISTS (
                SELECT 1 FROM pg_depend AS d
                WHERE d.classid = 'pg_class'::regclass AND d.objid = x.oid
                  AND d.refclassid = 'pg_class'::regclass AND d.refobjid = t.oid
                  AND d.refobjsubid = a.attnum))
         ORDER BY t.relname, x.relname, array_position(i.indkey::int2[], a.attnum)",
    )
    .fetch_all(&mut *conn)
    .await?;
    let references: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT t.relname::text, p.relname::text, c.conname::text
         FROM pg_constraint AS c
         JOIN pg_class AS t ON t.oid = c.conrelid
         JOIN pg_class AS p ON p.oid = c.confrelid
         JOIN pg_namespace AS n ON n.oid = t.relnamespace AND n.nspname = current_schema()
         WHERE c.contype = 'f'
         ORDER BY 1, 2, 3",
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut tables = Vec::with_capacity(names.len());
    for name in names {
        let mut table = Table {
            name: name.clone(),
            columns: Vec::new(),
            key: Vec::new(),
            indexes: Vec::new(),
            self_references: references
                .iter()
                .filter(|(child, parent, _)| child == name && parent == name)
                .map(|(_, _, constraint)| constraint.clone())
                .collect(),
        };
        for (_, column, type_name, identity) in columns.iter().filter(|(table, column, ..)| {
            table == name && !live_tv_clean::COLUMNS.contains(&column.as_str())
        }) {
            table.columns.push(Column {
                name: column.clone(),
                kind: kind(type_name).ok_or_else(|| {
                    refused(format!(
                        "{}.{} has the type {type_name}, which Ferrofin does not use",
                        quoted(name),
                        quoted(column)
                    ))
                })?,
                identity: *identity,
            });
        }
        for (_, index, primary, column) in indexes.iter().filter(|(table, ..)| table == name) {
            let Some(at) = table.columns.iter().position(|c| c.name == *column) else {
                continue;
            };
            if *primary {
                table.key.push(at);
            }
            match table.indexes.last_mut() {
                Some((last, places)) if last == index => places.push(at),
                _ => table.indexes.push((index.clone(), vec![at])),
            }
        }
        tables.push(table);
    }
    let parents: Vec<(String, String)> = references
        .into_iter()
        .map(|(child, parent, _)| (child, parent))
        .collect();
    parents_first(tables, &parents)
}

/// What a column of the PostgreSQL type `name` stores.
fn kind(name: &str) -> Option<BindKind> {
    Some(match name {
        "boolean" => BindKind::Bool,
        "integer" => BindKind::I32,
        "bigint" => BindKind::I64,
        "double precision" => BindKind::F64,
        "text" => BindKind::Text,
        "bytea" => BindKind::Bytes,
        _ => return None,
    })
}

/// `tables` with every table after the ones it references (`(child, parent)`
/// pairs); a reference to itself or to a table not copied does not count.
fn parents_first(mut tables: Vec<Table>, references: &[(String, String)]) -> Result<Vec<Table>> {
    let mut sorted: Vec<Table> = Vec::with_capacity(tables.len());
    while !tables.is_empty() {
        let waiting = |table: &Table| {
            references.iter().any(|(child, parent)| {
                *child == table.name
                    && parent != child
                    && tables.iter().any(|other| other.name == *parent)
            })
        };
        let (later, ready): (Vec<_>, Vec<_>) = tables.iter().cloned().partition(waiting);
        if ready.is_empty() {
            let names: Vec<&str> = later.iter().map(|table| table.name.as_str()).collect();
            return Err(refused(format!(
                "the foreign keys of {} form a circle",
                names.join(", ")
            )));
        }
        sorted.extend(ready);
        tables = later;
    }
    Ok(sorted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str) -> Table {
        Table {
            name: name.to_owned(),
            columns: Vec::new(),
            key: Vec::new(),
            indexes: Vec::new(),
            self_references: Vec::new(),
        }
    }

    #[test]
    fn a_table_comes_after_the_ones_it_references() {
        let references = [("a", "b"), ("b", "c"), ("c", "c"), ("c", "elsewhere")]
            .map(|(child, parent)| (child.to_owned(), parent.to_owned()));
        let sorted = parents_first(vec![table("a"), table("b"), table("c")], &references)
            .expect("no circle");
        let names: Vec<&str> = sorted.iter().map(|table| table.name.as_str()).collect();
        assert_eq!(names, ["c", "b", "a"]);

        let circle =
            [("a", "b"), ("b", "a")].map(|(child, parent)| (child.to_owned(), parent.to_owned()));
        let error = parents_first(vec![table("a"), table("b")], &circle).expect_err("a circle");
        assert_eq!(
            error.to_string(),
            "the copy is refused: the foreign keys of a, b form a circle"
        );
    }
}
