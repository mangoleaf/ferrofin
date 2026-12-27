//! `webvtt_to_assa::convert`: libse's own `WebVttToAssaTest` cases, transliterated, and
//! its bounds on a crafted file. Whole files are checked against Jellyfin's output in
//! `subtitle_libse_conversions.rs`.

use ferrofin_mediaencoding::subtitles::dotnet::{Color, Decimal};
use ferrofin_mediaencoding::subtitles::model::{Paragraph, Subtitle};
use ferrofin_mediaencoding::subtitles::ssa::to_text_ass;
use ferrofin_mediaencoding::subtitles::ssa_style::ssa_styles_from_header;
use ferrofin_mediaencoding::subtitles::webvtt_to_assa::convert;
use rstest::rstest;

fn subtitle(header: &str, texts: &[&str]) -> Subtitle {
    Subtitle {
        header: header.to_owned(),
        paragraphs: texts
            .iter()
            .map(|text| Paragraph {
                text: (*text).to_owned(),
                ..Paragraph::default()
            })
            .collect(),
        ..Subtitle::default()
    }
}

/// `WebVttToAssaTest.TestStyles1`.
#[test]
fn each_rule_becomes_a_style() {
    let header = "WEBVTT\r\n\r\nSTYLE\r\n::cue(.background-color_transparent) {\r\n  background-color: rgba(255,255,255,0.0);\r\n}\r\n::cue(.color_EBEBEB) {\r\n  color: rgba(235,235,235,1.000000);\r\n}\r\n::cue(.font-family_Arial) {\r\n  font-family: Arial;\r\n}\r\n::cue(.font-style_normal) {\r\n  font-style: normal;\r\n}\r\n::cue(.font-weight_normal) {\r\n  font-weight: normal;\r\n}\r\n::cue(.text-shadow_#101010-3px) {\r\n  text-shadow: #101010 3px;\r\n}\r\n::cue(.font-style_italic) {\r\n  font-style: italic;\r\n}";
    let styles = ssa_styles_from_header(&convert(&subtitle(header, &[])).header);
    let names: Vec<&str> = styles.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Default",
            ".background-color_transparent",
            ".color_EBEBEB",
            ".font-family_Arial",
            ".font-style_normal",
            ".font-weight_normal",
            ".text-shadow_#101010-3px",
            ".font-style_italic",
        ]
    );
    assert_eq!(styles[2].primary.r, 235);
    assert_eq!(styles[3].font_name, "Arial");
    assert!(!styles[4].italic);
    assert!(!styles[5].bold);
    assert_eq!(styles[6].shadow_width, Decimal::from_int(3));
    assert!(styles[7].italic);
}

/// `WebVttToAssaTest.TestStyles2`.
#[test]
fn a_rule_on_one_line_becomes_a_style() {
    let header = "STYLE\r\n::cue(.styledotEAC118) { color:#EAC118 }\r\n::cue(.styledotaqua) { color:aqua }\r\n::cue(.styledotaquadotitalic) { color:aqua;font-style:italic }\r\n::cue(.styledotitalic) { font-style:italic }\r\n::cue(.styledotEAC118dotitalic) { color:#EAC118;font-style:italic }";
    let styles = ssa_styles_from_header(&convert(&subtitle(header, &[])).header);
    let read: Vec<(&str, Color, bool)> = styles[1..]
        .iter()
        .map(|s| (s.name.as_str(), s.primary, s.italic))
        .collect();
    let color = |r, g, b| Color { a: 255, r, g, b };
    let (gold, aqua) = (color(234, 193, 24), color(0, 255, 255));
    assert_eq!(
        read,
        [
            (".styledotEAC118", gold, false),
            (".styledotaqua", aqua, false),
            (".styledotaquadotitalic", aqua, true),
            (".styledotitalic", Color::WHITE, true),
            (".styledotEAC118dotitalic", gold, true),
        ]
    );
}

/// `WebVttToAssaTest`'s `TestLineStyles1`, `TestLineStyles2`, `TestItalicInline`,
/// `TestBoldInline` and `TestUnderlineInline`: the cue's text and the style it names.
#[rstest]
#[case::one_class_names_the_style(
    "STYLE\r\n::cue(.styledotEAC118) { color:#EAC118 }",
    "<c.styledotEAC118>Hi</c>",
    "Hi",
    ".styledotEAC118"
)]
#[case::two_classes_are_override_tags(
    "STYLE\r\n::cue(.styleItalic) { font-style:italic }\r\n::cue(.styleColor123456) {  color:#123456 }",
    "<c.styleItalic.styleColor123456>Hi</c>",
    "{\\c&H563412\\i1}Hi",
    "Default"
)]
#[case::italic(
    "",
    "Hallo <i>italic</i> world.",
    "Hallo {\\i1}italic{\\i0} world.",
    "Default"
)]
#[case::bold(
    "",
    "Hallo <b>bold</b> world.",
    "Hallo {\\b1}bold{\\b0} world.",
    "Default"
)]
#[case::underline(
    "",
    "Hallo <u>underline</u> world.",
    "Hallo {\\u1}underline{\\u0} world.",
    "Default"
)]
fn a_cue_takes_its_classes(
    #[case] header: &str,
    #[case] text: &str,
    #[case] expected: &str,
    #[case] style: &str,
) {
    let converted = convert(&subtitle(header, &[text]));
    assert_eq!(converted.paragraphs[0].text, expected);
    assert_eq!(converted.paragraphs[0].extra.as_deref(), Some(style));
    let line = format!(",{style},,0,0,0,,{expected}");
    assert!(to_text_ass(&converted, "untitled").contains(&line));
}

/// Deliberate divergence: libse takes these for an ASS, SSA or TTML header and leaves the
/// class tags as text.
#[rstest]
fn a_note_does_not_decide_the_conversion(
    #[values(
        "[V4+ Styles]",
        "[V4 Styles]",
        "http://www.w3.org/ns/ttml",
        "http://www.w3.org/2006/10/ttaf1"
    )]
    marker: &str,
) {
    let header = format!("WEBVTT\n\nNOTE {marker}\n\nSTYLE\n::cue(.a) {{ color: red }}");
    let ass = to_text_ass(&subtitle(&header, &["<c.a>one</c>"]), "untitled");
    assert!(ass.starts_with("[Script Info]\n"), "{ass}");
    assert!(ass.ends_with(",.a,,0,0,0,,one\n"), "{ass}");
}

/// A `STYLE` block and a cue are untrusted. Each of these would write gigabytes, or take
/// minutes, if the work grew with the square of the file.
#[test]
fn a_crafted_file_stays_bounded() {
    // Every `</c>` repeats up to the whole cue; past the limit the tags are only removed,
    // here and in the cues after.
    let many = 200_000;
    let closing = "x</c>".repeat(many);
    let converted = convert(&subtitle("WEBVTT", &[&closing, "a<c.i>b</c>c"]));
    assert_eq!(converted.paragraphs[0].text, "x".repeat(many));
    assert_eq!(converted.paragraphs[1].text, "abc");

    // Every span writes its rule's font name, in one cue or in many, and every rule that
    // repeats a name is written as the first one.
    let font = "F".repeat(many);
    let rules = "::cue(.a) { color: red }\n".repeat(20_000);
    let header = format!("WEBVTT\n\nSTYLE\n::cue(.a) {{ font-family: {font} }}\n{rules}");
    let spans = "<c.a>".repeat(many);
    let mut texts = vec!["<c.a>x"; 20_000];
    texts.insert(0, &spans);
    let converted = convert(&subtitle(&header, &texts));
    assert!(converted.header.len() < 40 * 1024 * 1024);
    assert_eq!(converted.paragraphs[0].text, "");
    assert_eq!(converted.paragraphs[20_000].text, "x");

    // Many rules, each looked up by name; tags nested in tags; tags never closed.
    let rule = |i: usize| format!("::cue(.k{i}) {{ color: red }}");
    let rules = (0..20_000).map(rule).collect::<Vec<_>>().join("\n");
    let joined = "<c.a".repeat(many) + &">".repeat(many);
    let unfinished = "<c.a".repeat(many);
    let header = format!("WEBVTT\n\nSTYLE\n{rules}");
    let converted = convert(&subtitle(&header, &["<c.k7>x</c>", &joined, &unfinished]));
    assert_eq!(ssa_styles_from_header(&converted.header).len(), 20_001);
    assert_eq!(converted.paragraphs[0].extra.as_deref(), Some(".k7"));
    assert_eq!(converted.paragraphs[1].text, "");
    assert_eq!(converted.paragraphs[2].text, unfinished);
}
