//! JSON text as .NET's `System.Text.Json` writes it.
//!
//! `serde_json` and `System.Text.Json` agree on what a JSON document means but
//! not on its bytes: .NET's default `JavaScriptEncoder` escapes HTML-sensitive
//! characters and everything outside printable ASCII. Where Ferrofin answers
//! with text a Jellyfin client or a byte-for-byte comparison reads (an ASP.NET
//! `ValidationProblemDetails`, a script the JavaScript Injector serves), it
//! writes strings with [`string`].

/// A string literal as `JsonSerializer.Serialize(string)` writes it, with
/// `JavaScriptEncoder.Default`: `\b \t \n \f \r \\` as such, the printable
/// ASCII characters but `" & ' + < >` and the grave accent, and every other
/// UTF-16 unit as an upper-case `\uXXXX` (`JsonWriterHelper.Escaping`, .NET 10).
#[must_use]
pub fn string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            '"' | '&' | '\'' | '+' | '<' | '>' | '`' => push_hex(&mut out, c),
            ' '..='~' => out.push(c),
            _ => push_hex(&mut out, c),
        }
    }
    out.push('"');
    out
}

/// `c` as `\uXXXX`, one per UTF-16 unit.
fn push_hex(out: &mut String, c: char) {
    use std::fmt::Write as _;
    let mut units = [0u16; 2];
    for unit in c.encode_utf16(&mut units) {
        // Writing into a String cannot fail.
        let _ = write!(out, "\\u{unit:04X}");
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    #[rstest]
    #[case::empty("", r#""""#)]
    #[case::plain("Hello, world", r#""Hello, world""#)]
    #[case::quote("a\"b", r#""a\u0022b""#)]
    #[case::html_sensitive("<>&'+`", r#""\u003C\u003E\u0026\u0027\u002B\u0060""#)]
    #[case::backslash("\\", r#""\\""#)]
    #[case::short_escapes("\u{8}\t\n\u{c}\r", r#""\b\t\n\f\r""#)]
    #[case::controls("\u{0}\u{1f}\u{7f}", r#""\u0000\u001F\u007F""#)]
    #[case::ascii_kept(
        "~ !#$%()*,-./:;=?@[]^_{|}09AZaz",
        r#""~ !#$%()*,-./:;=?@[]^_{|}09AZaz""#
    )]
    #[case::latin("\u{e9}", r#""\u00E9""#)]
    #[case::emoji("\u{1f3ac}", r#""\uD83C\uDFAC""#)]
    #[case::line_separator("\u{2028}", r#""\u2028""#)]
    #[case::after_non_ascii("\u{e9}\"\n", r#""\u00E9\u0022\n""#)]
    fn strings_escape_as_dotnets_default_encoder(#[case] text: &str, #[case] expected: &str) {
        assert_eq!(super::string(text), expected);
    }
}
