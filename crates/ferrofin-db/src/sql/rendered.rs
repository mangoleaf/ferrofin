//! PostgreSQL's text of the statements that ran, kept so that the next run has it.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use super::{AssertSqlSafe, Error, SqlSafeStr as _, SqlStr, render};

/// How many bytes of text are kept, SQLite's and PostgreSQL's together. The 679
/// statements of a full synthetic run take 1.5 MB.
const KEPT_BYTES: usize = 4 * 1024 * 1024;

/// The longest text that is kept, with SQLite's. A list of more than 256 values has
/// a text for each length (`padded_in_list`), so a long one rarely comes again, and
/// 32 of the longest fit, so none takes much of the room.
const LONGEST_KEPT: usize = KEPT_BYTES / 32;

/// The texts made so far, for every connection of the process.
static TEXTS: LazyLock<Texts> = LazyLock::new(Texts::default);

#[derive(Default)]
struct Texts(RwLock<Kept>);

#[derive(Default)]
struct Kept {
    /// PostgreSQL's texts by SQLite's.
    texts: HashMap<SqlStr, SqlStr>,
    /// The length of both.
    bytes: usize,
}

impl Kept {
    /// Keeps `text`, PostgreSQL's of `sql`, and returns the one kept. Together they
    /// are no longer than [`LONGEST_KEPT`].
    fn keep(&mut self, sql: SqlStr, text: SqlStr) -> SqlStr {
        // Another thread may have been first.
        if let Some(text) = self.texts.get(sql.as_str()) {
            return text.clone();
        }
        let bytes = sql.as_str().len() + text.as_str().len();
        // shortcut: a full map starts anew, which costs each statement one
        // rendering. Drop the least used once a server is seen to do that often.
        if self.bytes + bytes > KEPT_BYTES {
            *self = Self::default();
        }
        self.bytes += bytes;
        self.texts.insert(sql, text.clone());
        text
    }
}

impl Texts {
    fn get(&self, sql: SqlStr) -> Result<SqlStr, Error> {
        // Nothing in here panics halfway through a change, so what a panic left is
        // whole.
        let kept = self.0.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(text) = kept.texts.get(sql.as_str()) {
            return Ok(text.clone());
        }
        drop(kept);
        let text = render(sql.as_str()).map_err(|error| Error::Protocol(error.to_string()))?;
        // Shared, so that a run does not copy it.
        let text = AssertSqlSafe(Arc::<str>::from(text)).into_sql_str();
        if sql.as_str().len() + text.as_str().len() > LONGEST_KEPT {
            return Ok(text);
        }
        let mut kept = self.0.write().unwrap_or_else(PoisonError::into_inner);
        Ok(kept.keep(sql, text))
    }
}

/// PostgreSQL's text of `sql`, SQLite's.
///
/// # Errors
/// [`Error::Protocol`] with the reason when no rule makes one ([`render()`]).
/// Nothing is sent to the server then.
pub(super) fn rendered(sql: SqlStr) -> Result<SqlStr, Error> {
    TEXTS.get(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(sql: &str) -> SqlStr {
        AssertSqlSafe(sql).into_sql_str()
    }

    #[test]
    fn a_text_is_made_once() {
        let texts = Texts::default();
        let first = texts.get(text("SELECT ?1")).expect("rendered");
        assert_eq!(first, "SELECT $1");
        let second = texts.get(text("SELECT ?1")).expect("rendered");
        assert!(std::ptr::eq(first.as_str(), second.as_str()));
        assert_eq!(texts.0.read().expect("the texts").bytes, 18);
    }

    #[test]
    fn what_is_kept_stays_bounded() {
        let texts = Texts::default();
        let kept = || {
            let kept = texts.0.read().expect("the texts");
            let bytes = kept
                .texts
                .iter()
                .map(|(a, b)| a.as_str().len() + b.as_str().len());
            assert_eq!(kept.bytes, bytes.sum::<usize>());
            assert!(kept.bytes <= KEPT_BYTES);
            kept.texts.len()
        };
        let literal = "x".repeat(LONGEST_KEPT / 2 - 100);
        let mut most = 0;
        for n in 0..100 {
            let sql = format!("SELECT '{literal}', {n}");
            assert_eq!(texts.get(text(&sql)).expect("rendered"), sql);
            most = most.max(kept());
        }
        assert_eq!(most, 32, "how many of the longest fit");
        let before = kept();
        let sql = format!("SELECT '{literal}{literal}'");
        assert_eq!(texts.get(text(&sql)).expect("rendered"), sql);
        assert_eq!(kept(), before, "a text too long is kept");
    }

    /// Two threads can make the same text at once.
    #[test]
    fn a_text_that_is_there_already_stays() {
        let mut kept = Kept::default();
        let first = kept.keep(text("SELECT ?1"), text("SELECT $1"));
        kept.bytes = KEPT_BYTES;
        let second = kept.keep(text("SELECT ?1"), text("SELECT $1"));
        assert!(std::ptr::eq(first.as_str(), second.as_str()));
        assert_eq!((kept.texts.len(), kept.bytes), (1, KEPT_BYTES));
    }

    #[test]
    fn a_text_that_no_rule_makes_is_an_error() {
        let refused = Texts::default().get(text("SELECT nothing_known(1)"));
        let error = refused.expect_err("refused").to_string();
        assert!(error.contains("the function nothing_known"), "{error}");
    }
}
