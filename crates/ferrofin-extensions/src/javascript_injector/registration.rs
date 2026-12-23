//! Scripts other compiled-in extensions hand over (owner decision D2): a port
//! of upstream's `JavaScriptRegistrationService`, as edits of the saved
//! configuration's `PluginJavaScripts` list.

use ferrofin_traits::javascript_injector::ScriptRegistration;
use serde_json::{Map, Value};

use super::bundle::{is_blank, is_valid_src};

/// The longest script id, in UTF-16 code units (upstream's literal; D9).
const MAX_ID_LENGTH: usize = 100;
/// The longest script name, in UTF-16 code units (upstream's literal; D9).
const MAX_NAME_LENGTH: usize = 200;
/// The longest script, in UTF-16 code units: upstream's `MaxChars`, "~1MB
/// worth of UTF-16 chars" (D9).
const MAX_SCRIPT_LENGTH: usize = 1024 * 1024 / 2;

/// `string.Length`: UTF-16 code units.
fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `ValidatePayload`: the first rule the registration breaks, with upstream's
/// message, in upstream's order.
pub(super) fn validate(script: &ScriptRegistration) -> Result<(), &'static str> {
    let src = script.src.as_deref().filter(|src| !is_blank(src));
    if is_blank(&script.id) {
        Err("Script ID is required")
    } else if is_blank(&script.name) {
        Err("Script name is required")
    } else if is_blank(&script.script) && src.is_none() {
        Err("Script content or src is required")
    } else if src.is_some_and(|src| !is_valid_src(src)) {
        Err("Script src must be an http(s) URL or a root-relative path")
    } else if is_blank(&script.plugin_id) {
        Err("Plugin ID is required")
    } else if is_blank(&script.plugin_name) {
        Err("Plugin name is required")
    } else if length(&script.id) > MAX_ID_LENGTH {
        Err("Script ID cannot exceed 100 characters")
    } else if length(&script.name) > MAX_NAME_LENGTH {
        Err("Script name cannot exceed 200 characters")
    } else if length(&script.script) > MAX_SCRIPT_LENGTH {
        Err("Script content cannot exceed 1MB")
    } else {
        Ok(())
    }
}

/// The `PluginJavaScripts` list, taken out of `config` (an absent or
/// non-list member is an empty list); [`put_back`] returns it.
fn take_list(config: &mut Map<String, Value>) -> Vec<Value> {
    match config.remove("PluginJavaScripts") {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    }
}

fn put_back(config: &mut Map<String, Value>, list: Vec<Value>) {
    config.insert("PluginJavaScripts".to_owned(), Value::Array(list));
}

/// Whether `entry`'s `member` is `value`.
fn is(entry: &Value, member: &str, value: &str) -> bool {
    entry.get(member).and_then(Value::as_str) == Some(value)
}

/// `RegisterScript` on a valid registration: the entry with its id replaced in
/// place (`UpdateScriptEntry` sets every member, `Enabled` included), or a new
/// one appended (`CreateScriptEntry`).
pub(super) fn register(config: &mut Map<String, Value>, script: &ScriptRegistration) {
    let entry = serde_json::json!({
        "Name": script.name,
        "Script": script.script,
        "Src": script.src.clone().unwrap_or_default(),
        "Module": script.module,
        "Enabled": script.enabled,
        "RequiresAuthentication": script.requires_authentication,
        "Id": script.id,
        "PluginId": script.plugin_id,
        "PluginName": script.plugin_name,
        "PluginVersion": script.plugin_version.clone().unwrap_or_default(),
    });
    let mut list = take_list(config);
    match list
        .iter_mut()
        .find(|existing| is(existing, "Id", &script.id))
    {
        Some(existing) => *existing = entry,
        None => list.push(entry),
    }
    put_back(config, list);
}

/// `UnregisterScript`: removes the first entry with this id; whether it did.
pub(super) fn unregister(config: &mut Map<String, Value>, script_id: &str) -> bool {
    let mut list = take_list(config);
    let found = list.iter().position(|entry| is(entry, "Id", script_id));
    if let Some(index) = found {
        list.remove(index);
    }
    put_back(config, list);
    found.is_some()
}

/// `UnregisterAllScriptsFromPlugin`: removes every entry this plugin
/// registered; how many.
pub(super) fn unregister_plugin(config: &mut Map<String, Value>, plugin_id: &str) -> usize {
    let mut list = take_list(config);
    let before = list.len();
    list.retain(|entry| !is(entry, "PluginId", plugin_id));
    let removed = before - list.len();
    put_back(config, list);
    removed
}

#[cfg(test)]
mod tests;
