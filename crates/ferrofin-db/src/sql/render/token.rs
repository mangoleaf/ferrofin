//! SQLite's text cut into tokens ([`tokenize`]).

/// What a [`Token`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// A keyword, a function's name or a name without quotes.
    Word,
    /// A name in double quotes, its quotes among its text.
    Quoted,
    /// A string literal, its quotes among its text.
    Text,
    /// A number.
    Number,
    /// `?` or `?5`.
    Placeholder,
    /// An operator, or one of `( ) , .`.
    Symbol,
}

/// One token. White space and comments are only the space before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Token<'a> {
    pub kind: Kind,
    pub text: &'a str,
    /// Whether white space or a comment comes before it.
    pub spaced: bool,
}

/// The symbols of more than one character, a longer one before its own start.
const LONG_SYMBOLS: [&str; 10] = ["->>", "->", "<>", "!=", "<=", ">=", "==", "||", "<<", ">>"];

/// Cuts `sql` into tokens.
///
/// # Errors
/// Says what it found that is no part of a statement this crate writes: a
/// string or a comment with no end, a blob literal, a named placeholder, a name
/// in brackets or backticks.
pub(super) fn tokenize(sql: &str) -> Result<Vec<Token<'_>>, String> {
    let mut tokens = Vec::with_capacity(sql.len() / 4);
    let mut rest = sql;
    let mut spaced = false;
    while let Some(first) = rest.chars().next() {
        if let Some(length) = gap(rest, first)? {
            spaced = true;
            rest = &rest[length..];
            continue;
        }
        let (kind, length) = match first {
            '\'' => (Kind::Text, quoted(rest, '\'')?),
            '"' => (Kind::Quoted, quoted(rest, '"')?),
            '?' => (
                Kind::Placeholder,
                1 + run(&rest[1..], |c| c.is_ascii_digit()),
            ),
            '0'..='9' => (Kind::Number, number(rest)?),
            'a'..='z' | 'A'..='Z' | '_' => {
                let length = run(rest, |c| c.is_ascii_alphanumeric() || c == '_');
                if rest[length..].starts_with('\'') {
                    return Err(format!("the literal {}'…'", &rest[..length]));
                }
                (Kind::Word, length)
            }
            _ => (Kind::Symbol, symbol(rest, first)?),
        };
        let (text, tail) = rest.split_at(length);
        tokens.push(Token { kind, text, spaced });
        spaced = false;
        rest = tail;
    }
    Ok(tokens)
}

/// How long the white space or the comment `rest` starts with is.
fn gap(rest: &str, first: char) -> Result<Option<usize>, String> {
    Ok(if first.is_ascii_whitespace() {
        Some(run(rest, |c| c.is_ascii_whitespace()))
    } else if rest.starts_with("--") {
        Some(run(rest, |c| c != '\n'))
    } else if let Some(comment) = rest.strip_prefix("/*") {
        // SQLite's end at the first `*/`, PostgreSQL's nest.
        let end = comment.find("*/").ok_or("a comment with no end")?;
        Some(end + 4)
    } else {
        None
    })
}

/// How many bytes at the start of `rest` are characters `is` takes.
fn run(rest: &str, is: impl Fn(char) -> bool) -> usize {
    rest.find(|c| !is(c)).unwrap_or(rest.len())
}

/// How long the quoted text `rest` starts with is. A quote in it is doubled.
fn quoted(rest: &str, quote: char) -> Result<usize, String> {
    let mut at = 1;
    while let Some(end) = rest[at..].find(quote) {
        at += end + 1;
        if !rest[at..].starts_with(quote) {
            return Ok(at);
        }
        at += 1;
    }
    Err(format!("a {quote} with no end"))
}

/// How long the number `rest` starts with is.
fn number(rest: &str) -> Result<usize, String> {
    let length = run(rest, |c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    let text = &rest[..length];
    let plain = text.chars().all(|c| c.is_ascii_digit() || c == '.');
    // Hexadecimal, an exponent, digits in groups: nothing here writes them.
    if plain && text.matches('.').count() <= 1 {
        Ok(length)
    } else {
        Err(format!("the number {text}"))
    }
}

/// How long the symbol `rest` starts with is.
fn symbol(rest: &str, first: char) -> Result<usize, String> {
    if let Some(long) = LONG_SYMBOLS.iter().find(|long| rest.starts_with(**long)) {
        return Ok(long.len());
    }
    if "()=<>+-*/%&|~,.;".contains(first) {
        return Ok(1);
    }
    Err(format!("the character {first}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<&str> {
        tokenize(sql)
            .expect("tokens")
            .iter()
            .map(|token| token.text)
            .collect()
    }

    /// A `?`, a keyword or a quote inside a string, a name or a comment is a
    /// part of it.
    #[test]
    fn quotes_and_comments_hold_what_is_in_them() {
        assert_eq!(
            texts("SELECT 'it''s ?1 -- x' , \"a\"\"b?\" -- ?2 'open\n/* ?3 \" */ ,?4"),
            ["SELECT", "'it''s ?1 -- x'", ",", "\"a\"\"b?\"", ",", "?4"]
        );
        assert_eq!(texts("''''"), ["''''"]);
        assert_eq!(texts(r"'\' || '%'"), [r"'\'", "||", "'%'"]);
        // SQLite ends a comment at the first `*/`.
        assert_eq!(texts("1 /* a /* b */ 2 /*/ 3 */ 4"), ["1", "2", "4"]);
    }

    #[test]
    fn symbols_are_as_long_as_they_can_be() {
        assert_eq!(
            texts("a<=b->>'$.x'->c||1.5<>-2!=(b.*)"),
            [
                "a", "<=", "b", "->>", "'$.x'", "->", "c", "||", "1.5", "<>", "-", "2", "!=", "(",
                "b", ".", "*", ")"
            ]
        );
    }

    #[test]
    fn a_token_knows_whether_a_space_comes_before_it() {
        let spaced: Vec<bool> = tokenize("a --x\n b/**/c(d")
            .expect("tokens")
            .iter()
            .map(|token| token.spaced)
            .collect();
        assert_eq!(spaced, [false, true, true, false, false]);
    }

    #[rstest::rstest]
    #[case("SELECT 'a", "a ' with no end")]
    #[case("SELECT \"a''", "a \" with no end")]
    #[case("SELECT 1 /* a", "a comment with no end")]
    #[case("SELECT x'00'", "the literal x'…'")]
    #[case("SELECT 0x1F", "the number 0x1F")]
    #[case("SELECT 1.2.3", "the number 1.2.3")]
    #[case("SELECT :id", "the character :")]
    #[case("SELECT $1", "the character $")]
    #[case("SELECT [a]", "the character [")]
    #[case("SELECT `a`", "the character `")]
    #[case("SELECT é", "the character é")]
    fn what_it_does_not_know_is_an_error(#[case] sql: &str, #[case] error: &str) {
        assert_eq!(tokenize(sql), Err(error.to_owned()));
    }
}
