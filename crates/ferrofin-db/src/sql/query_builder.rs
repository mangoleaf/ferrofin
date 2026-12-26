//! SQL put together at run time ([`QueryBuilder`]).

use std::fmt::{Display, Write as _};

use super::{AssertSqlSafe, Backend, Bind, Binds, Query, QueryAs, QueryScalar, SqlSafeStr as _};

/// A statement put together a piece at a time, with sqlx's names and call shape.
///
/// [`push`](Self::push) takes SQL, never a value from outside:
/// [`push_bind`](Self::push_bind) takes those. The text is SQLite's, byte for
/// byte what sqlx's builder writes, with a bare `?` for each bind.
///
/// It differs from sqlx's in how it is owned. A value is recorded, not encoded,
/// so what is bound by reference has to outlive the builder (`'q`), as in
/// [`Query`]. `build` and its kind take the builder, so nothing can be pushed
/// after them and there is no `reset`. [`sql`](Self::sql) lends the text.
#[derive(Clone)]
pub struct QueryBuilder<'q> {
    sql: String,
    binds: Binds<'q>,
    plan_each_time: bool,
    without_arrays: bool,
}

impl<'q> QueryBuilder<'q> {
    /// A statement that starts with `init`.
    pub fn new(init: impl Into<String>) -> Self {
        Self::with_arguments(init, Binds::default())
    }

    /// A statement that starts with `init`, whose placeholders `binds` fills:
    /// one taken apart ([`Query::into_parts`]) and gone on with.
    pub fn with_arguments(init: impl Into<String>, binds: Binds<'q>) -> Self {
        Self {
            sql: init.into(),
            binds,
            plan_each_time: false,
            without_arrays: false,
        }
    }

    /// Has PostgreSQL plan the statement for its binds at every run. Otherwise it does so in
    /// a connection's first five runs only, and may then keep one plan for any binds.
    ///
    /// For a statement that such a plan makes much slower: one that binds a value with far
    /// more rows than most, such as a library among folders. The connection does not keep it,
    /// so each run also parses and plans it, in a round trip of its own. Changes nothing on
    /// SQLite, whose plans do not depend on the binds.
    pub fn plan_each_time(&mut self) -> &mut Self {
        self.plan_each_time = true;
        self
    }

    /// Has PostgreSQL bind the values of each list one by one (`IN ($1, $2)`), where it
    /// would bind the list as one array (`= ANY ($1)`).
    ///
    /// For a statement that is slower with an array. PostgreSQL makes the plan for any binds
    /// without knowing them, and expects ten values in an array, however many it will hold.
    /// With few, that plan looks more costly than it is, and the connection does not settle on
    /// it. Values bound one by one are counted. Changes nothing on SQLite, which has no arrays.
    pub fn lists_without_arrays(&mut self) -> &mut Self {
        self.without_arrays = true;
        self
    }

    /// The backend the statement is built for, for a fragment whose shape
    /// differs between them.
    #[must_use]
    pub fn backend(&self) -> Backend {
        Backend::Sqlite
    }

    /// The text so far.
    #[must_use]
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Adds SQL.
    ///
    /// # Panics
    /// When `sql` cannot be formatted, which no string or number does.
    pub fn push(&mut self, sql: impl Display) -> &mut Self {
        write!(self.sql, "{sql}").expect("SQL that formats");
        self
    }

    /// Adds a placeholder and binds `value` to it.
    pub fn push_bind(&mut self, value: impl Bind<'q>) -> &mut Self {
        self.sql.push('?');
        self.binds.push(value.into_bind());
        self
    }

    /// Adds a list, `separator` between its items.
    pub fn separated(&mut self, separator: &'static str) -> Separated<'_, 'q> {
        Separated {
            builder: self,
            separator,
            started: false,
        }
    }

    /// Adds `VALUES (…), (…)`, one group per row, which `push_row` fills. There
    /// has to be a row, as SQL has no empty `VALUES`: a debug build panics
    /// without one, as sqlx's does.
    pub fn push_values<T>(
        &mut self,
        rows: impl IntoIterator<Item = T>,
        mut push_row: impl FnMut(Separated<'_, 'q>, T),
    ) -> &mut Self {
        self.push("VALUES ");
        let mut groups = self.separated(", ");
        for row in rows {
            groups.push("(");
            push_row(groups.builder.separated(", "), row);
            groups.push_unseparated(")");
        }
        debug_assert!(groups.started, "no row for VALUES");
        self
    }

    /// The statement, its rows, if any, read as [`Row`](super::Row)s.
    #[cfg_attr(debug_assertions, track_caller)]
    pub fn build(self) -> Query<'q> {
        Query {
            sql: AssertSqlSafe(self.sql).into_sql_str(),
            on_postgres: None,
            binds: self.binds,
            plan_each_time: self.plan_each_time,
            without_arrays: self.without_arrays,
            waiting: None,
            #[cfg(debug_assertions)]
            origin: super::run_time::Origin::here(),
        }
    }

    /// The statement, its rows read as `T`s ([`query_as`](super::query_as)).
    #[cfg_attr(debug_assertions, track_caller)]
    pub fn build_query_as<T>(self) -> QueryAs<'q, T> {
        self.build().read_as()
    }

    /// The statement, its rows read as their first column
    /// ([`query_scalar`](super::query_scalar)).
    #[cfg_attr(debug_assertions, track_caller)]
    pub fn build_query_scalar<T>(self) -> QueryScalar<'q, T> {
        QueryScalar {
            inner: self.build_query_as(),
        }
    }
}

/// A list a [`QueryBuilder`] is adding ([`QueryBuilder::separated`]).
pub struct Separated<'b, 'q> {
    builder: &'b mut QueryBuilder<'q>,
    separator: &'static str,
    /// Whether an item is in, so that the next one follows a separator.
    started: bool,
}

impl<'q> Separated<'_, 'q> {
    /// Adds an item of SQL.
    pub fn push(&mut self, sql: impl Display) -> &mut Self {
        self.separate().push_unseparated(sql)
    }

    /// Adds an item that is a placeholder, and binds `value` to it.
    pub fn push_bind(&mut self, value: impl Bind<'q>) -> &mut Self {
        self.separate().push_bind_unseparated(value)
    }

    /// Adds SQL to the item, or after the list.
    pub fn push_unseparated(&mut self, sql: impl Display) -> &mut Self {
        self.builder.push(sql);
        self
    }

    /// Adds a placeholder to the item and binds `value` to it.
    pub fn push_bind_unseparated(&mut self, value: impl Bind<'q>) -> &mut Self {
        self.builder.push_bind(value);
        self
    }

    /// Begins an item.
    fn separate(&mut self) -> &mut Self {
        if self.started {
            self.builder.push(self.separator);
        }
        self.started = true;
        self
    }
}
