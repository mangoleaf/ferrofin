//! Ferrofin's name in jellyfin-web where "Jellyfin" names this server:
//! Ferrofin's own, under the plugin's "Use Ferrofin branding" switch (D1 and
//! D4 of the "Ferrofin branding in the web client" plan). The page shell's
//! title and application name, the installed app's name in `manifest.json`,
//! and the translation strings of [`KEYS`] are rewritten in the response only;
//! the files on disk are never changed.
//!
//! Each `Jellyfin` becomes `Ferrofin`: the same length in ASCII letters, so a
//! rewritten file keeps its length and needs no escaping. Lower-case
//! `jellyfin` (`jellyfin.example.com`) and spellings in other scripts stay.

use std::sync::LazyLock;

use regex::Regex;

const JELLYFIN: &str = "Jellyfin";
const FERROFIN: &str = "Ferrofin";

/// The translation keys whose English text (jellyfin-web 12.4's
/// `src/strings/en-us.json`) uses "Jellyfin" for this server (D4): every key
/// that names it but two. `LabelDisplayLanguageHelp` means Jellyfin's
/// translation project, and `ConfirmEndPlayerSession` ("shut Jellyfin down on
/// {0}") the app on another device. Renamed in every language; keys that name
/// Jellyfin in some translations only stay as they are.
pub(super) const KEYS: [&str; 19] = [
    "AllowStreamSharingHelp",
    "EncodingFormatHelp",
    "ErrorAddingMediaPathToVirtualFolder",
    "ErrorDeletingItem",
    "ErrorDeletingLyrics",
    "KnownProxiesHelp",
    "LabelAutomaticDiscoveryHelp",
    "LabelPublishedServerUriHelp",
    "MessageChromecastConnectionError",
    "MessageConfirmRestart",
    "PlaybackErrorPlaceHolder",
    "PleaseRestartServerName",
    "ServerRestartNeededAfterPluginInstall",
    "UnsupportedPlayback",
    "UserProfilesIntro",
    "WelcomeToProject",
    "WizardCompleted",
    "WriteAccessRequired",
    "XmlTvPathHelp",
];

/// A per-language translation file at the web root, as jellyfin-web's build
/// names it (`<language>-json.<hash>.chunk.js`, from the `[request]` chunk
/// name of `src/lib/globalize/index.js`): it matches all 108 of 12.4 and none
/// of its other files. `es_419` is why a region may hold digits.
static TRANSLATION_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z]{2,3}(?:[-_][A-Za-z0-9]{2,4})?-json\.[0-9a-f]{20}\.chunk\.js$")
        .expect("a valid pattern")
});

/// The installed app's name and short name in `manifest.json`.
static MANIFEST_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"("(?:name|short_name)"\s*:\s*")Jellyfin""#).expect("a valid pattern")
});

/// What opens a translation file's strings: webpack's
/// `<module>.exports=JSON.parse('…')`, whose parameter is `e`, `n` or `a`.
const STRINGS_LITERAL: &str = ".exports=JSON.parse('";

/// Whether `web_path`, below `/web/`, is a file this module rewrites.
pub(super) fn brands(web_path: &str) -> bool {
    web_path == "manifest.json" || TRANSLATION_FILE.is_match(web_path)
}

/// `index.html` with Ferrofin's name in its `<title>` and its
/// `application-name`, or `None` when it has neither as jellyfin-web ships
/// them.
pub(super) fn page_shell(html: &str) -> Option<String> {
    const TITLE: &str = "<title>Jellyfin</title>";
    const APPLICATION_NAME: &str = r#"<meta name="application-name" content="Jellyfin">"#;
    if !html.contains(TITLE) && !html.contains(APPLICATION_NAME) {
        return None;
    }
    Some(html.replace(TITLE, "<title>Ferrofin</title>").replace(
        APPLICATION_NAME,
        r#"<meta name="application-name" content="Ferrofin">"#,
    ))
}

/// A file [`brands`] names, with Ferrofin's name where Jellyfin's names this
/// server, or `None` when there is nothing to rename.
pub(super) fn rebrand(web_path: &str, text: &str) -> Option<String> {
    if web_path == "manifest.json" {
        match MANIFEST_NAME.replace_all(text, "${1}Ferrofin\"") {
            std::borrow::Cow::Owned(manifest) => Some(manifest),
            std::borrow::Cow::Borrowed(_) => None,
        }
    } else if TRANSLATION_FILE.is_match(web_path) {
        translations(text)
    } else {
        None
    }
}

/// A translation file with each `Jellyfin` in the values of [`KEYS`] renamed.
/// `"Key":"` is always a member: inside a value its quotes would be escaped
/// (`\\"`). The five files that are an object literal (`{}`) hold no literal
/// and go out as they are.
fn translations(text: &str) -> Option<String> {
    const _: () = assert!(JELLYFIN.len() == FERROFIN.len());
    let strings = text.find(STRINGS_LITERAL)? + STRINGS_LITERAL.len();
    let mut renamed: Option<String> = None;
    for key in KEYS {
        let member = format!("\"{key}\":\"");
        for (at, _) in text[strings..].match_indices(&member) {
            let start = strings + at + member.len();
            let Some(end) = value_end(text, start) else {
                continue;
            };
            let value = &text[start..end];
            if value.contains(JELLYFIN) {
                // The same length: every offset into `text` holds in the copy.
                renamed
                    .get_or_insert_with(|| text.to_owned())
                    .replace_range(start..end, &value.replace(JELLYFIN, FERROFIN));
            }
        }
    }
    renamed
}

/// Where the JSON string value starting at `start` ends (its closing quote),
/// inside the JavaScript string literal webpack wraps the JSON in. Each
/// literal escape (`\\`, `\'`) is one character of the JSON text; a JSON
/// escape (`\"` there, written `\\"` in the file) is skipped whole.
fn value_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut at = start;
    let mut escaped = false;
    while at < bytes.len() {
        // One character of the JSON text, and how many bytes the literal
        // spends on it. UTF-8 continuation bytes are never `\` or `"`.
        let (json, width) = if bytes[at] == b'\\' {
            (*bytes.get(at + 1)?, 2)
        } else {
            (bytes[at], 1)
        };
        if escaped {
            escaped = false;
        } else if json == b'\\' {
            escaped = true;
        } else if json == b'"' {
            return Some(at);
        }
        at += width;
    }
    None
}
