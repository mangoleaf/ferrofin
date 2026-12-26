//! A statement as the rules read it, and the text they make of it.

use std::ops::Range;

use super::names;
use super::token::{Kind, Token, tokenize};

#[cfg(test)]
thread_local! {
    /// How often this thread looked at a token: what a statement costs, without a
    /// clock.
    pub(super) static LOOKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn count_look() {
    #[cfg(test)]
    LOOKS.set(LOOKS.get() + 1);
}

/// A statement's tokens, how its brackets nest, what it reads from, and the
/// edits the rules make. The rules look only at the tokens, which stay
/// SQLite's, so none sees what another wrote.
pub(super) struct Statement<'a> {
    tokens: Vec<Token<'a>>,
    /// For a `(` or a `CASE`, its `)` or `END`, and the reverse.
    partner: Vec<Option<usize>>,
    /// The innermost `(` or `CASE` each token is in.
    parent: Vec<Option<usize>>,
    sources: Vec<Source<'a>>,
    /// Where each `UNION` is.
    unions: Vec<usize>,
    edits: Vec<Edit>,
}

/// What a rule makes of one token.
#[derive(Debug, Clone, Default)]
struct Edit {
    before: String,
    /// `None`: the token as it is. An empty text drops it.
    text: Option<String>,
    after: String,
    /// The token names a function of several arguments that is NULL when any of
    /// them is, and this is PostgreSQL's, which skips a NULL.
    null_if_any: Option<&'static str>,
}

/// One table, subquery or function a statement names after `FROM`, `JOIN`,
/// `INTO` or `UPDATE`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Source<'a> {
    /// Where its name is, or the `(` of a subquery.
    pub at: usize,
    /// The bracket it is directly in.
    pub parent: Option<usize>,
    /// The name of a table or a common table expression.
    pub table: Option<&'a str>,
    /// What the statement calls it: its alias, else its name.
    pub alias: Option<&'a str>,
}

/// What stands between two operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operator {
    /// `=`, `<` and their like.
    Symbol,
    /// The `=` of an `UPDATE`'s `SET`.
    Assign,
    /// `IS`, or `IS NOT` when it is `not`.
    Is { not: bool },
    /// `LIKE` or `NOT LIKE`.
    Like,
    /// `IN (…)` or `NOT IN (…)`.
    In,
    /// `IN "Table"` or `NOT IN "Table"`.
    InTable,
    /// `BETWEEN … AND …`, whose second operand is both bounds.
    Between,
}

/// Two operands and what compares them.
#[derive(Debug, Clone)]
pub(super) struct Comparison {
    pub operator: Operator,
    /// Where the operator is, without its `NOT`.
    pub at: usize,
    pub left: Range<usize>,
    pub right: Range<usize>,
}

impl<'a> Statement<'a> {
    /// Reads `sql`.
    ///
    /// # Errors
    /// Says what is no statement: what [`tokenize`] does not know, a bracket
    /// with no other end, a second statement.
    pub(super) fn read(sql: &'a str) -> Result<Self, String> {
        let mut tokens = tokenize(sql)?;
        if tokens.last().is_some_and(|token| token.text == ";") {
            tokens.pop();
        }
        if tokens.iter().any(|token| token.text == ";") {
            return Err("more than one statement".to_owned());
        }
        let count = tokens.len();
        let mut statement = Self {
            tokens,
            partner: vec![None; count],
            parent: vec![None; count],
            sources: Vec::new(),
            unions: Vec::new(),
            edits: vec![Edit::default(); count],
        };
        statement.unions = (0..count)
            .filter(|&at| statement.word(at, "UNION"))
            .collect();
        statement.pair_brackets()?;
        statement.find_sources();
        Ok(statement)
    }

    fn pair_brackets(&mut self) -> Result<(), String> {
        let mut open: Vec<usize> = Vec::new();
        for at in 0..self.tokens.len() {
            let closes = if self.symbol(at, ")") {
                Some("(")
            } else if self.word(at, "END") {
                Some("CASE")
            } else {
                None
            };
            if let Some(opener) = closes {
                let start = open
                    .pop()
                    .filter(|&start| self.tokens[start].text.eq_ignore_ascii_case(opener))
                    .ok_or_else(|| format!("a {} with no {opener}", self.tokens[at].text))?;
                self.partner[start] = Some(at);
                self.partner[at] = Some(start);
            }
            self.parent[at] = open.last().copied();
            if self.symbol(at, "(") || self.word(at, "CASE") {
                open.push(at);
            }
        }
        match open.last() {
            Some(&start) => Err(format!("a {} with no end", self.tokens[start].text)),
            None => Ok(()),
        }
    }

    fn find_sources(&mut self) {
        for at in 0..self.tokens.len() {
            let distinct_from = at > 0 && self.word(at - 1, "DISTINCT");
            if self.word(at, "FROM") && !distinct_from {
                self.find_sources_of_from(at + 1);
            } else if self.word(at, "INTO") || self.word(at, "UPDATE") {
                self.find_source(at + 1);
            }
        }
    }

    /// The sources of a `FROM` whose list starts at `from`.
    fn find_sources_of_from(&mut self, from: usize) {
        const AFTER: [&str; 8] = [
            "WHERE",
            "GROUP",
            "HAVING",
            "ORDER",
            "LIMIT",
            "UNION",
            "SET",
            "RETURNING",
        ];
        self.find_source(from);
        let mut at = from;
        while at < self.tokens.len()
            && !self.closes(at)
            && !AFTER.iter().any(|word| self.word(at, word))
        {
            if self.symbol(at, ",") || self.word(at, "JOIN") {
                self.find_source(at + 1);
            }
            at = self.after(at);
        }
    }

    /// The source named at `at`, if one is.
    fn find_source(&mut self, at: usize) {
        if at >= self.tokens.len() {
            return;
        }
        let (table, end) = if self.symbol(at, "(") {
            (None, self.after(at))
        } else if self.name(at).is_none() {
            return;
        } else if self.symbol(at + 1, "(") && !self.word(at - 1, "INTO") {
            (None, self.after(at + 1))
        } else {
            (self.name(at), at + 1)
        };
        let alias = if self.word(end, "AS") { end + 1 } else { end };
        self.sources.push(Source {
            at,
            parent: self.parent[at],
            table,
            alias: self.name(alias).or(table),
        });
    }

    pub(super) fn len(&self) -> usize {
        self.tokens.len()
    }

    pub(super) fn token(&self, at: usize) -> Option<&Token<'a>> {
        count_look();
        self.tokens.get(at)
    }

    /// The token's text, or nothing past the end.
    pub(super) fn text(&self, at: usize) -> &'a str {
        count_look();
        self.tokens.get(at).map_or("", |token| token.text)
    }

    /// Whether the token is this keyword. A word after a `.` is a name.
    pub(super) fn word(&self, at: usize, word: &str) -> bool {
        self.is(at, Kind::Word)
            && self.tokens[at].text.eq_ignore_ascii_case(word)
            && !self.is_qualified(at)
    }

    /// Whether the token is one of these keywords.
    pub(super) fn any_word(&self, at: usize, words: &[&str]) -> bool {
        words.iter().any(|word| self.word(at, word))
    }

    pub(super) fn symbol(&self, at: usize, symbol: &str) -> bool {
        self.is(at, Kind::Symbol) && self.tokens[at].text == symbol
    }

    pub(super) fn is(&self, at: usize, kind: Kind) -> bool {
        count_look();
        self.tokens.get(at).is_some_and(|token| token.kind == kind)
    }

    /// Whether the token is the name of this function in a call.
    pub(super) fn is_call(&self, at: usize, function: &str) -> bool {
        self.word(at, function) && self.symbol(at + 1, "(")
    }

    /// Whether the token comes after a `.`.
    pub(super) fn is_qualified(&self, at: usize) -> bool {
        at > 0 && self.symbol(at - 1, ".")
    }

    /// Whether the token is a keyword, and no name.
    pub(super) fn is_keyword(&self, at: usize) -> bool {
        self.is(at, Kind::Word) && !self.is_qualified(at) && names::is_keyword(self.tokens[at].text)
    }

    /// The name the token is, without its quotes.
    pub(super) fn name(&self, at: usize) -> Option<&'a str> {
        count_look();
        let token = self.tokens.get(at)?;
        match token.kind {
            Kind::Quoted => Some(&token.text[1..token.text.len() - 1]),
            Kind::Word if !self.is_keyword(at) => Some(token.text),
            _ => None,
        }
    }

    /// The `)` or `END` of the bracket that starts at `at`, or the reverse.
    pub(super) fn partner(&self, at: usize) -> Option<usize> {
        count_look();
        self.partner.get(at).copied().flatten()
    }

    /// The innermost bracket the token is in.
    pub(super) fn parent(&self, at: usize) -> Option<usize> {
        count_look();
        self.parent.get(at).copied().flatten()
    }

    pub(super) fn opens(&self, at: usize) -> bool {
        self.partner(at).is_some_and(|other| other > at)
    }

    pub(super) fn closes(&self, at: usize) -> bool {
        self.partner(at).is_some_and(|other| other < at)
    }

    /// The token after this one, or after the bracket it starts.
    pub(super) fn after(&self, at: usize) -> usize {
        self.partner(at).filter(|&end| end > at).unwrap_or(at) + 1
    }

    /// The tokens of `range` that are in no bracket inside it, the brackets'
    /// own starts among them.
    pub(super) fn level(&self, range: Range<usize>) -> impl Iterator<Item = usize> + '_ {
        let mut at = range.start;
        std::iter::from_fn(move || {
            let current = (at < range.end).then_some(at)?;
            at = self.after(current);
            Some(current)
        })
    }

    /// The parts of `range` between its commas.
    pub(super) fn split(&self, range: Range<usize>) -> Vec<Range<usize>> {
        let mut parts = Vec::new();
        let mut start = range.start;
        for at in self.level(range.clone()) {
            if self.symbol(at, ",") {
                parts.push(start..at);
                start = at + 1;
            }
        }
        if start < range.end {
            parts.push(start..range.end);
        }
        parts
    }

    /// The arguments of the function named at `at`.
    pub(super) fn arguments(&self, at: usize) -> Vec<Range<usize>> {
        self.partner(at + 1)
            .map_or_else(Vec::new, |end| self.split(at + 2..end))
    }

    /// `range` without the brackets and the unary `+` around all of it.
    pub(super) fn bare(&self, mut range: Range<usize>) -> Range<usize> {
        while range.start < range.end {
            if self.symbol(range.start, "(") && self.after(range.start) == range.end {
                range = range.start + 1..range.end - 1;
            } else if self.symbol(range.start, "+") {
                range.start += 1;
            } else {
                break;
            }
        }
        range
    }

    /// Whether the token is one of the comparison symbols.
    pub(super) fn compares(&self, at: usize) -> bool {
        self.is(at, Kind::Symbol)
            && ["=", "==", "<>", "!=", "<", "<=", ">", ">="].contains(&self.tokens[at].text)
    }

    /// Whether an operand cannot hold the token.
    fn ends_operand(&self, at: usize) -> bool {
        self.compares(at)
            || self.symbol(at, ",")
            || (self.is_keyword(at) && !names::is_operand_keyword(self.tokens[at].text))
    }

    /// The operand that starts at `from`: what binds tighter than a comparison.
    pub(super) fn operand_from(&self, from: usize) -> Range<usize> {
        let mut at = from;
        while at < self.tokens.len() && !self.closes(at) && !self.ends_operand(at) {
            at = self.after(at);
        }
        from..at
    }

    /// The operand that ends before `to`.
    pub(super) fn operand_to(&self, to: usize) -> Range<usize> {
        let mut at = to;
        while at > 0 {
            let previous = at - 1;
            if self.closes(previous) {
                at = self.partner(previous).unwrap_or(previous);
            } else if self.opens(previous) || self.ends_operand(previous) {
                break;
            } else {
                at = previous;
            }
        }
        at..to
    }

    /// Every comparison and assignment.
    ///
    /// # Errors
    /// Refuses one that is an operand of another with no brackets around it.
    /// SQLite takes them from left to right; PostgreSQL has `LIKE`, `IN` and
    /// `BETWEEN` bind tighter than `=`, and `IS` looser.
    pub(super) fn comparisons(&self) -> Result<Vec<Comparison>, String> {
        let assignments = self.assignments();
        let mut found = Vec::new();
        for at in 0..self.tokens.len() {
            let Some((operator, right)) = self.comparison_at(at, &assignments)? else {
                continue;
            };
            let not = at > 0 && self.word(at - 1, "NOT") && !self.compares(at);
            let left = self.operand_to(if not { at - 1 } else { at });
            let next = if self.word(right.end, "ESCAPE") {
                right.end + 2
            } else {
                right.end
            };
            let chained = operator != Operator::Assign
                && (self.compares(next)
                    || self.any_word(next, &["IS", "LIKE", "IN", "BETWEEN"])
                    || (self.word(next, "NOT") && !right.is_empty()));
            if chained || left.is_empty() {
                return Err("a comparison of a comparison with no brackets around it".to_owned());
            }
            found.push(Comparison {
                operator,
                at,
                left,
                right,
            });
        }
        Ok(found)
    }

    /// The operator at `at` and its right operand.
    fn comparison_at(
        &self,
        at: usize,
        assignments: &[usize],
    ) -> Result<Option<(Operator, Range<usize>)>, String> {
        Ok(Some(if assignments.contains(&at) {
            let end = self
                .level(at + 1..self.len())
                .find(|&at| self.ends_assignment(at) || self.symbol(at, ","))
                .unwrap_or(self.len());
            (Operator::Assign, at + 1..end)
        } else if self.compares(at) {
            (Operator::Symbol, self.operand_from(at + 1))
        } else if self.word(at, "IS") {
            let not = self.word(at + 1, "NOT");
            let value = if not { at + 2 } else { at + 1 };
            (Operator::Is { not }, self.operand_from(value))
        } else if self.word(at, "LIKE") {
            (Operator::Like, self.operand_from(at + 1))
        } else if self.word(at, "IN") {
            if self.symbol(at + 1, "(") {
                (Operator::In, at + 1..self.after(at + 1))
            } else if self.name(at + 1).is_some() && !self.symbol(at + 2, "(") {
                (Operator::InTable, at + 1..at + 2)
            } else {
                return Err("IN with no list".to_owned());
            }
        } else if self.word(at, "BETWEEN") {
            let low = self.operand_from(at + 1);
            if !self.word(low.end, "AND") {
                return Err("BETWEEN with no AND".to_owned());
            }
            (
                Operator::Between,
                low.start..self.operand_from(low.end + 1).end,
            )
        } else {
            return Ok(None);
        }))
    }

    /// Whether the `SET` list is over at `at`.
    fn ends_assignment(&self, at: usize) -> bool {
        self.closes(at) || self.any_word(at, &["WHERE", "FROM", "RETURNING"])
    }

    /// Where the `=` of each `SET` item is.
    pub(super) fn assignments(&self) -> Vec<usize> {
        let mut found = Vec::new();
        for set in (0..self.tokens.len()).filter(|&at| self.word(at, "SET")) {
            let mut item_open = true;
            for at in self.level(set + 1..self.tokens.len()) {
                if self.ends_assignment(at) {
                    break;
                }
                if self.symbol(at, ",") {
                    item_open = true;
                } else if item_open && self.symbol(at, "=") {
                    found.push(at);
                    item_open = false;
                }
            }
        }
        found
    }

    /// The sources of the `SELECT` in `scope` that the token `at` is in, not
    /// those of another a `UNION` joins to it.
    fn sources_of(&self, scope: Option<usize>, at: usize) -> impl Iterator<Item = Source<'a>> {
        let unions = || {
            let unions = self.unions.iter().copied();
            unions.filter(move |&union| self.parent(union) == scope)
        };
        let start = unions().rfind(|&union| union < at).unwrap_or(0);
        let end = unions().find(|&union| union >= at).unwrap_or(self.len());
        self.sources
            .iter()
            .filter(move |source| source.parent == scope && (start..end).contains(&source.at))
            .copied()
    }

    /// What `alias` stands for in the query the token `at` is in, or in one
    /// around it.
    pub(super) fn source(&self, alias: &str, at: usize) -> Option<Source<'a>> {
        let mut scope = self.parent(at);
        loop {
            let found = self.sources_of(scope, at).find(|source| {
                source
                    .alias
                    .is_some_and(|name| name.eq_ignore_ascii_case(alias))
            });
            if found.is_some() {
                return found;
            }
            scope = self.parent(scope?);
        }
    }

    /// The sources of the innermost query around the token `at` that has any.
    pub(super) fn sources_around(&self, at: usize) -> Vec<Source<'a>> {
        let mut scope = self.parent(at);
        loop {
            let found: Vec<_> = self.sources_of(scope, at).collect();
            let Some(outer) = scope.filter(|_| found.is_empty()) else {
                return found;
            };
            scope = self.parent(outer);
        }
    }

    /// The sources in `range` that are the table, or the common table expression,
    /// `name`.
    pub(super) fn reads(&self, range: Range<usize>, name: &str) -> Vec<Source<'a>> {
        let is_read = |source: &&Source<'a>| {
            range.contains(&source.at)
                && source
                    .table
                    .is_some_and(|table| table.eq_ignore_ascii_case(name))
        };
        self.sources.iter().filter(is_read).copied().collect()
    }

    /// The table the column named at `at` is one of, if the statement says so.
    pub(super) fn table_of(&self, at: usize) -> Option<&'a str> {
        if self.is_qualified(at) {
            let alias = at.checked_sub(2)?;
            if self.word(alias, "EXCLUDED") {
                let mut sources = self.sources.iter();
                return sources
                    .find(|source| self.word(source.at - 1, "INTO"))?
                    .table;
            }
            return self.source(self.name(alias)?, at)?.table;
        }
        match self.sources_around(at).as_slice() {
            [only] => only.table,
            _ => None,
        }
    }

    /// The parts of the select list of the `SELECT` at `at`, without their
    /// aliases.
    pub(super) fn select_list(&self, at: usize) -> Vec<Range<usize>> {
        const AFTER: [&str; 9] = [
            "FROM",
            "WHERE",
            "GROUP",
            "HAVING",
            "ORDER",
            "LIMIT",
            "UNION",
            "ON",
            "RETURNING",
        ];
        let start = if self.any_word(at + 1, &["DISTINCT", "ALL"]) {
            at + 2
        } else {
            at + 1
        };
        let end = self
            .level(start..self.tokens.len())
            .find(|&at| self.closes(at) || self.any_word(at, &AFTER))
            .unwrap_or(self.tokens.len());
        self.split(start..end)
            .into_iter()
            .map(|item| {
                let alias = self.level(item.clone()).find(|&at| self.word(at, "AS"));
                item.start..alias.unwrap_or(item.end)
            })
            .collect()
    }

    /// Puts `before` and `after` around `range`, outside what is there already. In
    /// a broken statement an operand can be missing: nothing is put there.
    pub(super) fn wrap(&mut self, range: Range<usize>, before: &str, after: &str) {
        let edits = self.edits.get_mut(range).unwrap_or_default();
        if let Some(first) = edits.first_mut() {
            first.before.insert_str(0, before);
        }
        if let Some(last) = edits.last_mut() {
            last.after.push_str(after);
        }
    }

    /// Puts `text` in the token's place.
    pub(super) fn replace(&mut self, at: usize, text: &str) {
        self.edits[at].text = Some(text.to_owned());
    }

    /// Whether a rule put one of `texts` in the token's place.
    pub(super) fn is_replaced_by(&self, at: usize, texts: &[&str]) -> bool {
        let text = self.edits[at].text.as_deref();
        text.is_some_and(|text| texts.contains(&text))
    }

    /// Leaves the tokens out.
    pub(super) fn drop(&mut self, range: Range<usize>) {
        for edit in self.edits.iter_mut().skip(range.start).take(range.len()) {
            edit.text = Some(String::new());
        }
    }

    /// Has `function` stand for the one named at `at`, NULL when an argument is.
    pub(super) fn null_if_any(&mut self, at: usize, function: &'static str) {
        self.edits[at].null_if_any = Some(function);
    }

    /// The text the rules made.
    pub(super) fn finish(&self) -> String {
        self.written(0..self.tokens.len())
    }

    /// The text the rules have made of `range` so far.
    pub(super) fn written(&self, range: Range<usize>) -> String {
        let mut out = String::new();
        self.write(range, &mut out);
        out
    }

    fn write(&self, range: Range<usize>, out: &mut String) {
        let mut at = range.start;
        let mut spaced = false;
        while at < range.end {
            let edit = &self.edits[at];
            spaced |= self.tokens[at].spaced && at > range.start;
            let text = edit.text.as_deref().unwrap_or(self.tokens[at].text);
            if text.is_empty() && edit.before.is_empty() && edit.after.is_empty() {
                at += 1;
                continue;
            }
            if spaced && !out.ends_with(' ') && ![",", ")"].contains(&text) {
                out.push(' ');
            }
            spaced = false;
            out.push_str(&edit.before);
            if let Some(function) = edit.null_if_any {
                let end = self.after(at + 1) - 1;
                out.push_str(&self.null_if_any_text(at, function));
                out.push_str(&self.edits[end].after);
                at = end + 1;
            } else {
                out.push_str(text);
                out.push_str(&edit.after);
                at += 1;
            }
        }
    }

    fn null_if_any_text(&self, at: usize, function: &str) -> String {
        let arguments: Vec<String> = self
            .arguments(at)
            .into_iter()
            .map(|argument| self.written(argument))
            .collect();
        let nulls: Vec<String> = arguments
            .iter()
            .map(|argument| format!("({argument}) IS NULL"))
            .collect();
        format!(
            "CASE WHEN {} THEN NULL ELSE {function}({}) END",
            nulls.join(" OR "),
            arguments.join(", ")
        )
    }
}
