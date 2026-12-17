//! The Intro Skipper's support bundle (port of `IntroSkipper.Data.SupportBundle`,
//! `SupportBundleSection` and `SupportBundleEntry`, intro-skipper `12.0` `e29a760`):
//! the diagnostics the dashboard's Information tab shows, and their Markdown form
//! for a bug report.

use serde::{Deserialize, Serialize};

/// The diagnostics snapshot (`SupportBundle`): its sections in display order,
/// and the same rendered as GitHub-flavoured Markdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SupportBundle {
    /// The sections, in display order.
    pub sections: Vec<SupportBundleSection>,
    /// The bundle as Markdown: an entry section as a bullet list with each
    /// value in a code span, a text section as a fenced block, a collapsed
    /// section inside a `details` element.
    pub markdown: String,
}

/// A titled block of the bundle (`SupportBundleSection`), holding either
/// entries or preformatted text.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SupportBundleSection {
    /// The section title.
    pub title: String,
    /// Whether the body stays folded until expanded.
    pub collapsed: bool,
    /// The facts, or `None` for a text section.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<SupportBundleEntry>>,
    /// The preformatted text (raw ffmpeg output, say), or `None` for an
    /// entries section.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// One labelled fact of a section (`SupportBundleEntry`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SupportBundleEntry {
    /// A short label ("Plugin version").
    pub label: String,
    /// A single-line value.
    pub value: String,
}

impl SupportBundle {
    /// The bundle of `sections`, with its Markdown rendering.
    #[must_use]
    pub fn new(sections: Vec<SupportBundleSection>) -> Self {
        let markdown = render(&sections);
        Self { sections, markdown }
    }
}

impl SupportBundleSection {
    /// An entries section.
    #[must_use]
    pub fn entries(title: &str, entries: Vec<SupportBundleEntry>) -> Self {
        Self {
            title: title.to_owned(),
            entries: Some(entries),
            ..Self::default()
        }
    }

    /// A collapsed text section; `None` renders as "None".
    #[must_use]
    pub fn collapsed_text(title: &str, text: Option<String>) -> Self {
        Self {
            title: title.to_owned(),
            collapsed: true,
            text,
            ..Self::default()
        }
    }
}

impl SupportBundleEntry {
    /// The entry `label`: `value`.
    #[must_use]
    pub fn new(label: &str, value: impl Into<String>) -> Self {
        Self {
            label: label.to_owned(),
            value: value.into(),
        }
    }
}

/// `SupportBundle.Render`.
fn render(sections: &[SupportBundleSection]) -> String {
    let mut markdown = String::new();
    for section in sections {
        if !markdown.is_empty() {
            markdown.push('\n');
        }
        if section.collapsed {
            markdown.push_str("<details>\n<summary>");
            markdown.push_str(&section.title);
            markdown.push_str("</summary>\n\n");
            append_body(&mut markdown, section);
            markdown.push_str("\n</details>\n");
        } else {
            markdown.push_str("**");
            markdown.push_str(&section.title);
            markdown.push_str("**\n\n");
            append_body(&mut markdown, section);
        }
    }
    markdown
}

/// `SupportBundle.AppendBody`.
fn append_body(markdown: &mut String, section: &SupportBundleSection) {
    if let Some(text) = &section.text {
        // A fence longer than any backtick run in the text keeps the block intact.
        let fence = "`".repeat(3.max(longest_backtick_run(text) + 1));
        markdown.push_str(&fence);
        markdown.push('\n');
        markdown.push_str(text);
        if !text.ends_with('\n') {
            markdown.push('\n');
        }
        markdown.push_str(&fence);
        markdown.push('\n');
        return;
    }
    match &section.entries {
        Some(entries) if !entries.is_empty() => {
            for entry in entries {
                markdown.push_str("* ");
                markdown.push_str(&entry.label);
                markdown.push_str(": ");
                markdown.push_str(&code_span(&entry.value));
                markdown.push('\n');
            }
        }
        _ => markdown.push_str("None\n"),
    }
}

/// `SupportBundle.CodeSpan`: a code span longer than any backtick run in
/// `value`, so patterns and paths render verbatim. CommonMark strips one space
/// from each end of a span that starts and ends with one, so a value that
/// begins or ends with a backtick or a space is padded on both sides; an
/// all-space value is left alone, as the stripping rule skips it.
fn code_span(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let longest = longest_backtick_run(value);
    let delimiter = "`".repeat(longest + 1);
    let needs_padding = longest > 0
        || ((value.starts_with(' ') || value.ends_with(' '))
            && !value.trim_matches(' ').is_empty());
    if needs_padding {
        format!("{delimiter} {value} {delimiter}")
    } else {
        format!("{delimiter}{value}{delimiter}")
    }
}

/// `SupportBundle.LongestBacktickRun`.
fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn entry(label: &str, value: &str) -> SupportBundleEntry {
        SupportBundleEntry::new(label, value)
    }

    #[test]
    fn markdown_renders_entries_as_bullets_and_collapsed_text_in_details() {
        let bundle = SupportBundle::new(vec![
            SupportBundleSection::entries(
                "Overview",
                vec![entry("Plugin version", "1.2.3"), entry("FFmpeg", "okay")],
            ),
            SupportBundleSection::collapsed_text(
                "FFmpeg version",
                Some("ffmpeg version 7.1\nbuilt with gcc".to_owned()),
            ),
        ]);
        assert_eq!(
            bundle.markdown,
            "**Overview**\n\n* Plugin version: `1.2.3`\n* FFmpeg: `okay`\n\n<details>\n<summary>FFmpeg version</summary>\n\n```\nffmpeg version 7.1\nbuilt with gcc\n```\n\n</details>\n"
        );
    }

    #[test]
    fn markdown_empty_entries_render_as_none() {
        let bundle = SupportBundle::new(vec![SupportBundleSection::entries(
            "Changed settings",
            Vec::new(),
        )]);
        assert_eq!(bundle.markdown, "**Changed settings**\n\nNone\n");
        // A text section without text (no fingerprint failures) too.
        let bundle = SupportBundle::new(vec![SupportBundleSection::collapsed_text("Log", None)]);
        assert_eq!(
            bundle.markdown,
            "<details>\n<summary>Log</summary>\n\nNone\n\n</details>\n"
        );
    }

    #[test]
    fn markdown_values_with_backticks_get_longer_padded_code_spans() {
        let bundle = SupportBundle::new(vec![SupportBundleSection::entries(
            "Overview",
            vec![entry("Pattern", "a``b`"), entry("Empty", "")],
        )]);
        assert_eq!(
            bundle.markdown,
            "**Overview**\n\n* Pattern: ``` a``b` ```\n* Empty: \n"
        );
    }

    #[rstest]
    #[case(" foo ", "`  foo  `")]
    #[case("foo ", "` foo  `")]
    #[case("   ", "`   `")]
    #[case("foo", "`foo`")]
    fn markdown_values_with_boundary_spaces_are_padded_so_commonmark_keeps_them(
        #[case] value: &str,
        #[case] expected_span: &str,
    ) {
        let bundle = SupportBundle::new(vec![SupportBundleSection::entries(
            "Overview",
            vec![entry("Value", value)],
        )]);
        assert_eq!(
            bundle.markdown,
            format!("**Overview**\n\n* Value: {expected_span}\n")
        );
    }

    #[test]
    fn markdown_text_containing_fence_uses_longer_fence() {
        let bundle = SupportBundle::new(vec![SupportBundleSection::collapsed_text(
            "Log",
            Some("a\n```\nb".to_owned()),
        )]);
        assert!(
            bundle.markdown.contains("````\na\n```\nb\n````\n"),
            "{}",
            bundle.markdown
        );
    }

    #[test]
    fn markdown_fence_outgrows_longest_backtick_run_in_text() {
        let bundle = SupportBundle::new(vec![SupportBundleSection::collapsed_text(
            "Log",
            Some("a\n`````\nb".to_owned()),
        )]);
        assert!(
            bundle.markdown.contains("``````\na\n`````\nb\n``````\n"),
            "{}",
            bundle.markdown
        );
    }

    /// The JSON the dashboard's Information tab reads: PascalCase, a null
    /// `Entries` or `Text` left out, as Jellyfin's serializer writes it.
    #[test]
    fn it_serializes_as_the_dashboard_reads_it() {
        let bundle = SupportBundle::new(vec![
            SupportBundleSection::entries("Overview", vec![entry("FFmpeg", "okay")]),
            SupportBundleSection::collapsed_text("Failures", None),
        ]);
        assert_eq!(
            serde_json::to_value(&bundle).unwrap(),
            serde_json::json!({
                "Sections": [
                    {"Title": "Overview", "Collapsed": false, "Entries": [{"Label": "FFmpeg", "Value": "okay"}]},
                    {"Title": "Failures", "Collapsed": true},
                ],
                "Markdown": bundle.markdown,
            })
        );
    }
}
