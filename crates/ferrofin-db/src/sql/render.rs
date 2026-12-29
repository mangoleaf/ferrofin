//! PostgreSQL's text of a statement, made from the text SQLite runs.
//!
//! The source holds one text per statement, SQLite's, and SQLite runs it as it
//! is. [`render`] writes PostgreSQL's from it, token by token: placeholders,
//! planner pins, null-safe `IS`, booleans, `LIKE`, `COLLATE NOCASE`, `OR IGNORE`,
//! `rowid`, `LIMIT -1`, functions, the order of NULLs and of an inserted list,
//! recursive queries, a column beside a `MIN`, a list of groups, the ids a user's tags
//! reach and the order of a joined page. A list becomes one array, so the text can have
//! fewer parameters than the statement has binds ([`Param`]). The rules are in
//! `render/rules.rs`, `render/arrays.rs`, `render/update_or_ignore.rs`,
//! `render/recursive.rs` and `render/pages.rs`, each with the difference it bridges.
//!
//! **It fails closed.** A function, a keyword or an operator that no rule knows,
//! or a form whose meaning a rule cannot keep, is a [`RenderError`]. A form that
//! passes and that PostgreSQL has not is PostgreSQL's error. A form that would
//! give other rows with no error must be refused here, because nothing after
//! this would notice.
//!
//! What it cannot see, because a statement's text does not say it: whether a
//! value is a boolean when an `i64` is bound for it, whether a scalar subquery
//! finds more than one row (SQLite takes the first, PostgreSQL fails), and the
//! collation of a text no column is part of, which is the database's and not
//! `"C"`.

mod arrays;
mod names;
mod pages;
mod recursive;
mod rules;
mod statement;
#[cfg(test)]
mod tests;
mod token;
mod update_or_ignore;

pub use arrays::Param;
use statement::Statement;

/// A statement PostgreSQL's text could not be made of.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("no PostgreSQL text for {cause}, in: {sql}")]
pub struct RenderError {
    /// The form no rule knows.
    pub cause: String,
    /// The statement.
    pub sql: String,
}

/// Has SQLite check the foreign keys at the end of the transaction.
const FOREIGN_KEYS_LAST: &str = "PRAGMA defer_foreign_keys = ON";

/// The same for PostgreSQL.
const CONSTRAINTS_LAST: &str = "SET CONSTRAINTS ALL DEFERRED";

/// PostgreSQL's text of `sql`, a statement written for SQLite, with its lists as arrays.
/// Its parameters are not the binds then: [`render_as`] says what they are.
///
/// # Errors
/// Names the first form no rule knows.
pub fn render(sql: &str) -> Result<String, RenderError> {
    render_as(sql, true).map(|(text, _)| text)
}

/// [`render()`], and what each parameter of the text is made of: nothing when they are
/// the binds. Without `as_arrays` they always are: that text runs when a list has a value
/// no array can hold, and for a statement that says so
/// ([`QueryBuilder::lists_without_arrays`](super::QueryBuilder::lists_without_arrays)).
///
/// # Errors
/// As [`render()`], the same for both.
pub fn render_as(sql: &str, as_arrays: bool) -> Result<(String, Vec<Param>), RenderError> {
    if sql.trim() == FOREIGN_KEYS_LAST {
        return Ok((CONSTRAINTS_LAST.to_owned(), Vec::new()));
    }
    let refused = |cause: String| RenderError {
        cause,
        sql: sql.split_whitespace().collect::<Vec<_>>().join(" "),
    };
    let mut statement = Statement::read(sql).map_err(refused)?;
    if !statement.any_word(
        0,
        &[
            "SELECT",
            "WITH",
            "INSERT",
            "UPDATE",
            "DELETE",
            "SAVEPOINT",
            "RELEASE",
            "ROLLBACK",
        ],
    ) {
        return Err(refused(format!(
            "a {} statement",
            statement.text(0).to_uppercase()
        )));
    }
    let params = rules::apply(&mut statement, as_arrays).map_err(refused)?;
    Ok((statement.finish(), params))
}
