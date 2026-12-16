//! Upstream's `ValidatePayload` rules and the `PluginJavaScripts` edits.

use rstest::rstest;
use serde_json::json;

use super::*;

/// A registration upstream accepts.
fn valid() -> ScriptRegistration {
    ScriptRegistration {
        id: "ext-script".into(),
        name: "Extension script".into(),
        script: "run();".into(),
        plugin_id: "ext".into(),
        plugin_name: "Extension".into(),
        ..ScriptRegistration::default()
    }
}

fn list(config: &Map<String, Value>) -> &Vec<Value> {
    config["PluginJavaScripts"].as_array().expect("list")
}

#[test]
fn a_registration_is_enabled_by_default_and_valid_with_code_or_a_url() {
    assert!(ScriptRegistration::default().enabled);
    assert_eq!(validate(&valid()), Ok(()));
    let by_url = ScriptRegistration {
        script: String::new(),
        src: Some("/web/ext.js".into()),
        ..valid()
    };
    assert_eq!(validate(&by_url), Ok(()));
}

#[rstest]
#[case::id_blank(ScriptRegistration { id: " \t".into(), ..valid() }, "Script ID is required")]
#[case::name_blank(ScriptRegistration { name: String::new(), ..valid() }, "Script name is required")]
#[case::no_code_no_url(
    ScriptRegistration { script: " ".into(), src: Some("  ".into()), ..valid() },
    "Script content or src is required"
)]
#[case::protocol_relative_url(
    ScriptRegistration { src: Some("//evil.example/x.js".into()), ..valid() },
    "Script src must be an http(s) URL or a root-relative path"
)]
#[case::javascript_url(
    ScriptRegistration { src: Some("javascript:alert(1)".into()), ..valid() },
    "Script src must be an http(s) URL or a root-relative path"
)]
#[case::plugin_id_blank(ScriptRegistration { plugin_id: String::new(), ..valid() }, "Plugin ID is required")]
#[case::plugin_name_blank(ScriptRegistration { plugin_name: "\n".into(), ..valid() }, "Plugin name is required")]
#[case::id_too_long(ScriptRegistration { id: "i".repeat(101), ..valid() }, "Script ID cannot exceed 100 characters")]
#[case::name_too_long(ScriptRegistration { name: "n".repeat(201), ..valid() }, "Script name cannot exceed 200 characters")]
#[case::script_too_long(ScriptRegistration { script: "s".repeat(524_289), ..valid() }, "Script content cannot exceed 1MB")]
// The rules run in upstream's order: a blank name is reported before a bad URL.
#[case::first_rule_wins(
    ScriptRegistration { name: String::new(), src: Some("//x".into()), ..valid() },
    "Script name is required"
)]
fn each_rule_refuses_with_upstreams_message(
    #[case] script: ScriptRegistration,
    #[case] message: &str,
) {
    assert_eq!(validate(&script), Err(message));
}

/// The limits count UTF-16 code units, as `string.Length` does: a character
/// outside the Basic Multilingual Plane counts twice.
#[test]
fn the_limits_count_utf16_code_units() {
    let at_limit = ScriptRegistration {
        id: "\u{1F3AC}".repeat(50),
        name: "n".repeat(200),
        script: "s".repeat(524_288),
        ..valid()
    };
    assert_eq!(validate(&at_limit), Ok(()));
    let past = ScriptRegistration {
        id: "\u{1F3AC}".repeat(50) + "i",
        ..valid()
    };
    assert_eq!(
        validate(&past),
        Err("Script ID cannot exceed 100 characters")
    );
}

#[test]
fn a_registration_is_appended_with_every_member() {
    let mut config = Map::new();
    register(&mut config, &valid());
    assert_eq!(
        list(&config),
        &vec![json!({
            "Name": "Extension script",
            "Script": "run();",
            "Src": "",
            "Module": false,
            "Enabled": true,
            "RequiresAuthentication": false,
            "Id": "ext-script",
            "PluginId": "ext",
            "PluginName": "Extension",
            "PluginVersion": "",
        })]
    );
}

/// `UpdateScriptEntry` sets every member, `Enabled` included, in the entry's
/// place in the list.
#[test]
fn registering_an_id_again_updates_its_entry_in_place() {
    let mut config = Map::new();
    config.insert(
        "PluginJavaScripts".into(),
        json!([{ "Id": "first" }, { "Id": "ext-script", "Enabled": true }, { "Id": "last" }]),
    );
    let update = ScriptRegistration {
        script: "again();".into(),
        enabled: false,
        plugin_version: Some("2.0".into()),
        ..valid()
    };
    register(&mut config, &update);
    let scripts = list(&config);
    assert_eq!(scripts.len(), 3);
    assert_eq!(scripts[1]["Script"], "again();");
    assert_eq!(scripts[1]["Enabled"], false);
    assert_eq!(scripts[1]["PluginVersion"], "2.0");
    assert_eq!(scripts[2]["Id"], "last");
}

#[test]
fn a_missing_or_malformed_list_starts_empty() {
    let mut config = Map::new();
    config.insert("PluginJavaScripts".into(), Value::Null);
    register(&mut config, &valid());
    assert_eq!(list(&config).len(), 1);
}

#[test]
fn unregistering_by_id_removes_the_first_match() {
    let mut config = Map::new();
    config.insert(
        "PluginJavaScripts".into(),
        json!([{ "Id": "a" }, { "Id": "b" }, { "Id": "a" }]),
    );
    assert!(unregister(&mut config, "a"));
    assert_eq!(
        list(&config),
        &vec![json!({ "Id": "b" }), json!({ "Id": "a" })]
    );
    assert!(!unregister(&mut config, "missing"));
    assert_eq!(list(&config).len(), 2);
}

#[test]
fn unregistering_a_plugin_removes_all_of_its_scripts() {
    let mut config = Map::new();
    config.insert(
        "PluginJavaScripts".into(),
        json!([
            { "Id": "1", "PluginId": "ext" },
            { "Id": "2", "PluginId": "other" },
            { "Id": "3", "PluginId": "ext" },
        ]),
    );
    assert_eq!(unregister_plugin(&mut config, "ext"), 2);
    assert_eq!(
        list(&config),
        &vec![json!({ "Id": "2", "PluginId": "other" })]
    );
    assert_eq!(unregister_plugin(&mut config, "ext"), 0);
}
