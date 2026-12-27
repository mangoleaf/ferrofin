//! A WebVTT subtitle rewritten for the ASS writer.
//!
//! Hand-port of libse 4.0.12's `Nikse.SubtitleEdit.Core.Common.WebVttToAssa.Convert`
//! and the `WebVttHelper.GetStyles` it reads the header with, which
//! `AdvancedSubStationAlpha.ToText` runs on a subtitle whose header starts with
//! `WEBVTT`: each `::cue(name)` rule of a `STYLE` block becomes an ASS style, a cue that
//! is one `<c.class>` span gets the style of its class, other spans become override tags,
//! and every event gets its own layer.
//!
//! libse's output is kept as it is, oddities included, because it is what Jellyfin
//! sends: an override block lands in front of the text before its span, the text after a
//! cue's first `</c>` can repeat or keep a piece of a tag, and a `font-family` list shifts
//! the columns of its `Style:` line. Jellyfin passes no video size, so `GetPositionInfo`
//! and the font-size resampling, which do nothing without one, are left out.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::LazyLock;

use regex::Regex;

use super::dotnet::{Color, Decimal, eq_ordinal_ignore_case, int_try_parse, is_digit};
use super::libse_text::{split_to_lines, try_html_color_from_string};
use super::model::Subtitle;
use super::srt::NEWLINE;
use super::ssa_style::{
    DEFAULT_ASS_STYLE_FORMAT, MAX_REPEATED_TEXT, SsaStyle, ssa_styles_from_header,
};
use super::vtt::COLOR_CLASSES;

/// `WebVttHelper.NameRegex`. The patterns stop at U+FFFF because .NET matches UTF-16
/// units, of which a digit beyond it is two, neither a `\d`.
static RULE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\([.a-zA-Z\d#_\-&&[\x{0}-\x{FFFF}]]+\)").expect("valid regex"));
/// `WebVttHelper.PropertiesRegex`.
static RULE_PROPERTIES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{[.a-zA-Z\d:#\s,_;\-()&&[\x{0}-\x{FFFF}]]+\}").expect("valid regex")
});
/// `WebVttToAssa.LineTagRegex`.
static CLASS_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<c\.[a-zA-Z_.#\d\-&&[\x{0}-\x{FFFF}]]+>").expect("valid regex"));

/// `WebVttStyle`: what a rule sets, or the classes around a piece of text. libse's
/// `FontSize` is left out: `GetStyles` never sets it.
#[derive(Debug, Clone, Copy, Default)]
struct CueStyle<'a> {
    font_name: Option<&'a str>,
    color: Option<Color>,
    background: Option<Color>,
    shadow_color: Option<Color>,
    shadow_width: Option<i32>,
    italic: Option<bool>,
    bold: Option<bool>,
    underline: Option<bool>,
    strike_through: Option<bool>,
}

impl<'a> CueStyle<'a> {
    /// `WebVttToAssa.ApplyStyle(style, defaultStyle)`, which drops `StrikeThrough`.
    fn over(self, base: Self) -> Self {
        Self {
            font_name: self.font_name.or(base.font_name),
            color: self.color.or(base.color),
            background: self.background.or(base.background),
            shadow_color: self.shadow_color.or(base.shadow_color),
            shadow_width: self.shadow_width.or(base.shadow_width),
            italic: self.italic.or(base.italic),
            bold: self.bold.or(base.bold),
            underline: self.underline.or(base.underline),
            strike_through: None,
        }
    }

    /// `WebVttHelper.SetProperty` for each property of a rule.
    fn from_properties(properties: &'a str) -> Self {
        let mut style = Self::default();
        for property in properties.split(';') {
            // Exactly one colon, as `Split(':').Length != 2` asks.
            let Some((name, value)) = property
                .split_once(':')
                .filter(|(_, value)| !value.contains(':'))
            else {
                continue;
            };
            match (name.trim(), value.trim()) {
                (_, "") => {}
                ("color", value) => style.color = try_html_color_from_string(value).or(style.color),
                ("background-color", value) => {
                    style.background = try_html_color_from_string(value).or(style.background);
                }
                ("font-family", value) => style.font_name = Some(value),
                ("font-style", "italic" | "oblique") => style.italic = Some(true),
                ("font-style", "normal") => style.italic = Some(false),
                ("font-weight", "bold" | "bolder") => style.bold = Some(true),
                ("font-weight", "normal") => style.bold = Some(false),
                ("text-decoration", "underline") => style.underline = Some(true),
                ("text-decoration", "line-through") => style.strike_through = Some(true),
                ("text-shadow", value) => {
                    let mut parts = value.split(char::is_whitespace);
                    if let (Some(color), Some(width), None) =
                        (parts.next(), parts.next(), parts.next())
                        && let Some(color) = try_html_color_from_string(color)
                        && let Some(width) = int_try_parse(&width.replace("px", ""))
                    {
                        style.shadow_color = Some(color);
                        style.shadow_width = Some(width);
                    }
                }
                _ => {}
            }
        }
        style
    }

    /// The rule as an ASS style, one step of `WebVttToAssa.ConvertStyles`.
    fn to_ssa_style(self, name: &str) -> SsaStyle {
        let default = SsaStyle::default();
        SsaStyle {
            name: name.to_owned(),
            border_style: "3".to_owned(), // a box behind each line, in the outline colour
            font_name: self.font_name.unwrap_or(&default.font_name).to_owned(),
            primary: self.color.unwrap_or(default.primary),
            secondary: self.shadow_color.unwrap_or(default.secondary),
            outline: self.background.unwrap_or(default.outline),
            background: self
                .background
                .filter(|color| color.a == 0)
                .unwrap_or(default.background),
            bold: self.bold.unwrap_or(default.bold),
            italic: self.italic.unwrap_or(default.italic),
            underline: self.underline.unwrap_or(default.underline),
            strikeout: self.strike_through.unwrap_or(default.strikeout),
            shadow_width: self.shadow_width.map_or(default.shadow_width, |width| {
                Decimal::from_int(width.into())
            }),
            ..default
        }
    }

    /// `WebVttToAssa.WebVttToAssaInline`: the override block that turns the style on, or
    /// nothing when it sets nothing. `StrikeThrough` never reaches it ([`Self::over`]).
    fn to_override_block(self) -> String {
        let mut tags = String::new();
        // `AdvancedSubStationAlpha.GetSsaColorStringForEvent`.
        for (color, tag, alpha_tag) in [
            (self.color, "c", "alpha"),
            (self.background, "3c", "3a"),
            (self.shadow_color, "4c", "4a"),
        ] {
            if let Some(Color { a, r, g, b }) = color {
                if a < 255 {
                    let _ = write!(tags, "\\{alpha_tag}&H{:02X}&", 255 - a);
                }
                let _ = write!(tags, "\\{tag}&H{b:02X}{g:02X}{r:02X}");
            }
        }
        if let Some(width) = self.shadow_width {
            let _ = write!(tags, "\\shad{width}");
        }
        if let Some(name) = self.font_name {
            let _ = write!(tags, "\\fn{name}");
        }
        for (flag, tag) in [(self.italic, 'i'), (self.bold, 'b'), (self.underline, 'u')] {
            if let Some(on) = flag {
                let _ = write!(tags, "\\{tag}{}", u8::from(on));
            }
        }
        if tags.is_empty() {
            tags
        } else {
            format!("{{{tags}}}")
        }
    }
}

/// Port of `WebVttToAssa.Convert(subtitle, new SsaStyle(), 0, 0)`.
#[must_use]
pub fn convert(subtitle: &Subtitle) -> Subtitle {
    let rule_texts = rule_texts(&subtitle.header);
    let rules: Vec<_> = rule_texts
        .iter()
        .filter_map(|text| read_rule(text))
        .collect();
    let mut classes = HashMap::new();
    for &(name, style) in &rules {
        if let Some(class) = name.strip_prefix('.') {
            classes.entry(class).or_insert(style);
        }
    }

    let mut converted = subtitle.clone();
    let mut styles = vec![SsaStyle::default()];
    styles.extend(rules.iter().map(|(name, style)| style.to_ssa_style(name)));
    // libse reads the styles back from the header it wrote and writes them again, which
    // changes a font name with a comma, a negative shadow and a repeated name.
    converted.header = header(&ssa_styles_from_header(&header(&styles)));

    let mut budget = MAX_REPEATED_TEXT;
    for (layer, paragraph) in converted.paragraphs.iter_mut().enumerate() {
        paragraph.layer = i32::try_from(layer).unwrap_or(i32::MAX);
        paragraph.extra = Some("Default".to_owned());
        if !paragraph.text.contains('<') {
            continue;
        }
        let text = paragraph
            .text
            .replace("<i>", "{\\i1}")
            .replace("</i>", "{\\i0}")
            .replace("<b>", "{\\b1}")
            .replace("</b>", "{\\b0}")
            .replace("<u>", "{\\u1}")
            .replace("</u>", "{\\u0}");
        let text = text.trim();
        if let Some((class, inner)) = split_only_span(text)
            && classes.contains_key(class)
        {
            paragraph.extra = Some(format!(".{class}"));
            paragraph.text = inner;
        } else {
            paragraph.text = set_inline_styles(text, &classes, &mut budget);
        }
    }
    converted
}

/// `AdvancedSubStationAlpha.GetHeaderAndStylesFromAdvancedSubStationAlpha` over
/// `DefaultHeader`, whose title is empty.
fn header(styles: &[SsaStyle]) -> String {
    let mut header = format!(
        "[Script Info]{NEWLINE}; This is an Advanced Sub Station Alpha v4+ script.{NEWLINE}Title: {NEWLINE}\
         ScriptType: v4.00+{NEWLINE}PlayDepth: 0{NEWLINE}ScaledBorderAndShadow: Yes{NEWLINE}{NEWLINE}\
         [V4+ Styles]{NEWLINE}{DEFAULT_ASS_STYLE_FORMAT}{NEWLINE}"
    );
    for style in styles {
        header.push_str(&style.to_raw_ass());
        header.push_str(NEWLINE);
    }
    header.push_str(NEWLINE);
    header.push_str("[Events]");
    header
}

/// The text of each rule of the header's `STYLE` blocks, its lines trimmed and joined
/// by a space: the loop of `WebVttHelper.GetStyles`. Lines before the first `::cue(` are
/// dropped; in a later block they are a rule of their own.
fn rule_texts(header: &str) -> Vec<String> {
    let mut rules: Vec<String> = Vec::new();
    let mut in_style = false;
    for line in split_to_lines(header) {
        let line = line.trim();
        if !in_style {
            in_style = eq_ordinal_ignore_case(line, "STYLE");
        } else if line.is_empty() {
            in_style = false;
            if !rules.is_empty() {
                rules.push(String::new());
            }
        } else {
            if line.starts_with("::cue(") {
                rules.push(String::new());
            }
            if let Some(rule) = rules.last_mut() {
                rule.push_str(line);
                rule.push(' ');
            }
        }
    }
    rules
}

/// `WebVttHelper.AddStyle`: a rule's name, which keeps its dot, and its properties.
fn read_rule(text: &str) -> Option<(&str, CueStyle<'_>)> {
    let name = RULE_NAME.find(text)?.as_str().trim_matches(['(', ')']);
    let properties = RULE_PROPERTIES.find(text)?.as_str();
    let properties = properties.trim_matches(['{', '}', ' ']);
    Some((name, CueStyle::from_properties(properties)))
}

/// A cue that starts with `<c.`, ends with `</c>` and has one class tag: its class, and
/// its text without that tag and every `</c>`.
fn split_only_span(text: &str) -> Option<(&str, String)> {
    if !text.starts_with("<c.") || !text.ends_with("</c>") {
        return None;
    }
    let mut tags = CLASS_TAG.find_iter(text);
    let tag = tags.next()?;
    if tags.next().is_some() {
        return None;
    }
    let class = &tag.as_str()["<c.".len()..tag.len() - 1];
    let inner = format!("{}{}", &text[..tag.start()], &text[tag.end()..]);
    Some((class, inner.replace("</c>", "")))
}

const LESS_THAN: u16 = b'<' as u16;
const GREATER_THAN: u16 = b'>' as u16;
const SLASH: u16 = b'/' as u16;
const LETTER_C: u16 = b'c' as u16;

/// Whether `unit` can follow `tag`, the start of a `WebVttToAssa.LineTagRegexMore`
/// match (`</?c[a-z-_\.A-Z#\d]*>`).
fn continues_tag(tag: &[u16], unit: u16) -> bool {
    match tag {
        [_] => unit == LETTER_C || unit == SLASH,
        [_, SLASH] => unit == LETTER_C,
        _ => {
            unit == GREATER_THAN
                || char::from_u32(unit.into()).is_some_and(|c| {
                    c.is_ascii_alphabetic() || matches!(c, '-' | '_' | '.' | '#') || is_digit(c)
                })
        }
    }
}

/// `WebVttToAssa.SetInlineStyles`: takes every `<c…>` and `</c…>` tag out of a cue and
/// writes an override block for each `<c.class…>`. A `</c>` can repeat the whole cue and
/// a `<c.class>` writes its rule's font name; `budget` is what is left of
/// [`MAX_REPEATED_TEXT`] for them, in UTF-16 units.
///
/// libse searches the text from its start again after each tag it takes out; one pass
/// finds the same tags in the same order. Positions count UTF-16 units, as libse's do: a
/// copy it cuts through a surrogate pair leaves U+FFFD on each side.
fn set_inline_styles(
    input: &str,
    classes: &HashMap<&str, CueStyle<'_>>,
    budget: &mut usize,
) -> String {
    let text: Vec<u16> = input.encode_utf16().collect();
    // The text read so far without its tags, and where the unfinished ones in it start:
    // taking a tag out can join the two halves of another.
    let mut kept: Vec<u16> = Vec::with_capacity(text.len());
    let mut unfinished: Vec<usize> = Vec::new();

    let mut out: Vec<u16> = Vec::new();
    let mut start = 0;
    // libse sets a built-in class on the style object it has already listed for the span
    // outside, so that span keeps it; hence the shared cells.
    let mut current = Rc::new(Cell::new(CueStyle::default()));
    let mut spans: Vec<Rc<Cell<CueStyle<'_>>>> = Vec::new();

    for (i, &unit) in text.iter().enumerate() {
        if unit == LESS_THAN {
            unfinished.push(kept.len());
            kept.push(unit);
            continue;
        }
        let tag_start = unfinished.last().copied();
        kept.push(unit);
        let Some(index) = tag_start else {
            continue;
        };
        if !continues_tag(&kept[index..kept.len() - 1], unit) {
            // The unit stays in the text, so no tag around it can finish either.
            unfinished.clear();
            continue;
        }
        if unit != GREATER_THAN {
            continue;
        }

        let tag = String::from_utf16_lossy(&kept[index..]);
        if out.len() >= *budget {
            // Nothing left: only take the tags out.
        } else if tag == "</c>" {
            if index > start {
                // `Substring(start, Math.Min(text.Length - start, match.Index))`: `index`
                // units, not the `index - start` up to the tag.
                out.extend(kept[start..].iter().chain(&text[i + 1..]).take(index));
                start = index;
                if spans.pop().is_some() {
                    // `ApplyStyle` over every span still open: each already holds what
                    // the ones around it set, so the innermost is the result.
                    let outer = spans.last().map_or_default(|span| span.get());
                    current = Rc::new(Cell::new(outer));
                }
            }
        } else if let Some(names) = tag.strip_prefix("<c.") {
            for name in names.trim_end_matches('>').split('.') {
                let style = current.get();
                if let Some(rule) = classes.get(name) {
                    current = Rc::new(Cell::new(rule.over(style)));
                    continue;
                }
                current.set(match name {
                    "i" => CueStyle {
                        italic: Some(true),
                        ..style
                    },
                    "b" => CueStyle {
                        bold: Some(true),
                        ..style
                    },
                    "u" => CueStyle {
                        underline: Some(true),
                        ..style
                    },
                    _ => {
                        let known = COLOR_CLASSES.iter().find(|(class, _)| *class == name);
                        let color = known.map(|&(_, (r, g, b))| Color { a: 255, r, g, b });
                        CueStyle {
                            color: color.or(style.color),
                            ..style
                        }
                    }
                });
            }
            spans.push(Rc::clone(&current));
            out.extend(current.get().to_override_block().encode_utf16());
        }
        kept.truncate(index);
        unfinished.pop();
    }

    if out.len() > *budget {
        *budget = 0;
        return String::from_utf16_lossy(&kept);
    }
    *budget -= out.len();
    out.extend(kept.get(start..).unwrap_or_default());
    String::from_utf16_lossy(&out)
}
