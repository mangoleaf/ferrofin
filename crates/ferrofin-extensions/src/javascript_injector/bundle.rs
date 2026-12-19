//! The scripts bundles `public.js` and `private.js`: a port of
//! `JavaScriptInjectorController.GenerateScript` and the script-URL rules of
//! `JavaScriptRegistrationService`, text for text.

use serde::de::DeserializeOwned;

use super::{CustomJavaScriptEntry, PluginJavaScriptEntry};

/// The longest script URL accepted, in UTF-16 code units (`IsValidSrc`).
const MAX_SRC_LENGTH: usize = 2000;

/// What a missing or unreadable configuration bundles as (the controller's
/// answer while `Plugin.Instance.Configuration` is null).
pub(super) const CONFIGURATION_NOT_LOADED: &str = "/* Plugin configuration not loaded. */";

/// The configuration members a bundle reads. A save stores `null` for any
/// member and list elements as posted, so a `null` reads as the default and
/// each entry is read on its own: an entry with a member of the wrong kind is
/// skipped instead of emptying the whole bundle.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct BundleConfig {
    custom_java_scripts: Option<Vec<serde_json::Value>>,
    plugin_java_scripts: Option<Vec<serde_json::Value>>,
    allow_external_script_urls: Option<bool>,
}

/// The entries of `list` that read as `T`.
fn entries<T: DeserializeOwned>(list: Vec<serde_json::Value>, name: &str) -> Vec<T> {
    list.into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            // The error is not logged: it can quote the entry's script.
            serde_json::from_value(entry)
                .inspect_err(|_| {
                    tracing::warn!(
                        list = name,
                        index,
                        "JavaScript Injector entry skipped: not an entry of the expected shape"
                    );
                })
                .ok()
        })
        .collect()
}

/// Both bundles of the stored configuration `config`: (public, private).
pub(super) fn bundles(config: &[u8]) -> (String, String) {
    let config = match serde_json::from_slice::<BundleConfig>(config) {
        Ok(config) => config,
        Err(err) => {
            // Its position only: the message can quote a stored value.
            tracing::warn!(
                line = err.line(),
                column = err.column(),
                "JavaScript Injector configuration unreadable; no script is served until the next save"
            );
            return (
                CONFIGURATION_NOT_LOADED.to_owned(),
                CONFIGURATION_NOT_LOADED.to_owned(),
            );
        }
    };
    let custom: Vec<CustomJavaScriptEntry> = entries(
        config.custom_java_scripts.unwrap_or_default(),
        "CustomJavaScripts",
    );
    let plugin: Vec<PluginJavaScriptEntry> = entries(
        config.plugin_java_scripts.unwrap_or_default(),
        "PluginJavaScripts",
    );
    let allow_external = config.allow_external_script_urls.unwrap_or_default();
    let generate = |requires_auth| generate_script(&custom, &plugin, allow_external, requires_auth);
    (generate(false), generate(true))
}

/// `GenerateScript`: the enabled entries matching `requires_auth`, the
/// administrator's first, then the plugins'.
fn generate_script(
    custom: &[CustomJavaScriptEntry],
    plugin: &[PluginJavaScriptEntry],
    allow_external: bool,
    requires_auth: bool,
) -> String {
    let mut out = String::new();
    for entry in custom
        .iter()
        .filter(|s| s.enabled && s.requires_authentication == requires_auth)
    {
        if append_external_script(&mut out, entry, allow_external) {
            continue;
        }
        append_inline_script(
            &mut out,
            entry,
            &format!("User Script: {}", entry.name),
            &format!("Error in Injected JavaScript [\"{}\"]:", entry.name),
        );
    }
    for script in plugin
        .iter()
        .filter(|s| s.entry.enabled && s.entry.requires_authentication == requires_auth)
    {
        let entry = &script.entry;
        if append_external_script(&mut out, entry, allow_external) {
            continue;
        }
        append_inline_script(
            &mut out,
            entry,
            &format!(
                "Plugin Script: {} (from {})",
                entry.name, script.plugin_name
            ),
            &format!(
                "Error in Plugin JavaScript [\"{}\" from \"{}\"]:",
                entry.name, script.plugin_name
            ),
        );
    }
    out
}

/// `StringBuilder.AppendLine`, with the newline of the Linux servers Jellyfin
/// runs on.
fn line(out: &mut String, text: &str) {
    out.push_str(text);
    out.push('\n');
}

/// `string.IsNullOrWhiteSpace` (.NET's white space is Unicode's).
pub(super) fn is_blank(text: &str) -> bool {
    text.chars().all(char::is_whitespace)
}

/// `AppendExternalScript`: an entry with a URL, or a module, as its own
/// `<script>` element. Whether it handled the entry.
fn append_external_script(
    out: &mut String,
    entry: &CustomJavaScriptEntry,
    allow_external: bool,
) -> bool {
    let has_src = !is_blank(&entry.src);
    if !has_src && !entry.module {
        return false;
    }
    if has_src && !is_valid_src(&entry.src) {
        line(
            out,
            &format!(
                "console.error('JavaScript Injector: skipped script with invalid src', {});",
                json_string(&entry.name)
            ),
        );
        return true;
    }
    if has_src && !allow_external && is_external_src(&entry.src) {
        line(
            out,
            &format!(
                "console.warn('JavaScript Injector: skipped external script URL (enable \"Allow \
                 external script URLs\" in the plugin settings to load it)', {});",
                json_string(&entry.name)
            ),
        );
        return true;
    }
    if !has_src && is_blank(&entry.script) {
        return true;
    }
    let kind = if has_src { "External" } else { "Module" };
    line(
        out,
        &format!("/* {kind} Script: {} */", safe_comment(&entry.name)),
    );
    line(out, "(function() { try {");
    line(out, "var s = document.createElement('script');");
    if entry.module {
        line(out, "s.type = 'module';");
    }
    if has_src {
        line(out, &format!("s.src = {};", json_string(entry.src.trim())));
    } else {
        line(
            out,
            &format!("s.textContent = {};", json_string(&entry.script)),
        );
    }
    line(out, "document.head.appendChild(s);");
    line(
        out,
        "} catch (e) { console.error('Error loading script:', e); } })();",
    );
    true
}

/// `AppendInlineScript`: the script carried as a string literal, parsed
/// first so a syntax error is reported under its name and skipped, then
/// inserted as its own `<script>` element. A blank script adds nothing.
fn append_inline_script(
    out: &mut String,
    entry: &CustomJavaScriptEntry,
    label: &str,
    error_message: &str,
) {
    if is_blank(&entry.script) {
        return;
    }
    let error_message = json_string(error_message);
    let mut wrapped = String::new();
    line(&mut wrapped, "(function() { try {");
    line(&mut wrapped, &entry.script);
    line(
        &mut wrapped,
        &format!("}} catch (e) {{ console.error({error_message}, e); }} }})();"),
    );
    wrapped.push_str("//# sourceURL=JavaScriptInjector/");
    wrapped.push_str(&safe_source_url_name(&entry.name));
    wrapped.push_str(".js");

    line(out, &format!("/* {} */", safe_comment(label)));
    line(out, "(function() { try {");
    line(out, &format!("var code = {};", json_string(&wrapped)));
    line(
        out,
        "try { new Function(code); } catch (e) { if (e instanceof SyntaxError) {",
    );
    line(
        out,
        &format!(
            "console.error({}, e.message); return; }} }}",
            json_string(&format!(
                "JavaScript Injector: skipped \"{}\" because it has a syntax error:",
                entry.name
            ))
        ),
    );
    line(out, "var s = document.createElement('script');");
    line(out, "s.textContent = code;");
    line(out, "document.head.appendChild(s);");
    line(
        out,
        &format!("}} catch (e) {{ console.error({error_message}, e); }} }})();"),
    );
}

/// `SafeComment`: `text` safe inside a `/* */` comment.
fn safe_comment(text: &str) -> String {
    text.replace("*/", "* /").replace(['\r', '\n'], " ")
}

/// `SafeSourceUrlName`: ASCII letters, digits, `-`, `_` and `.` kept, every
/// other UTF-16 unit an `_`, leading and trailing `_` trimmed; `script` when
/// nothing is left.
fn safe_source_url_name(name: &str) -> String {
    let mut safe = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            safe.push(c);
        } else {
            safe.extend(std::iter::repeat_n('_', c.len_utf16()));
        }
    }
    let trimmed = safe.trim_matches('_');
    if trimmed.is_empty() {
        "script".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `JavaScriptRegistrationService.IsValidSrc`: a path on this server
/// (`/…`, never `//` or `/\`) or an absolute `http`/`https` URL, at most
/// [`MAX_SRC_LENGTH`] UTF-16 units and no control character, once trimmed.
/// The absolute URL is parsed by WHATWG rules (`url`), where upstream's
/// `Uri.TryCreate` has its own on malformed input.
pub(super) fn is_valid_src(src: &str) -> bool {
    let src = src.trim();
    if src.encode_utf16().count() > MAX_SRC_LENGTH || src.chars().any(char::is_control) {
        return false;
    }
    if src.starts_with("//") || src.starts_with("/\\") {
        return false;
    }
    if src.starts_with('/') {
        return true;
    }
    url::Url::parse(src).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// `JavaScriptRegistrationService.IsExternalSrc`: not a path on this server.
pub(super) fn is_external_src(src: &str) -> bool {
    !src.trim().starts_with('/')
}

/// A string literal as `JsonSerializer.Serialize(string)` writes it, with
/// `JavaScriptEncoder.Default`: `\b \t \n \f \r \\` as such, the printable
/// ASCII characters but `" & ' + < >` and the grave accent, and every other
/// UTF-16 unit as an upper-case `\uXXXX` (`JsonWriterHelper.Escaping`, .NET 10).
pub(super) fn json_string(text: &str) -> String {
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
mod tests;
