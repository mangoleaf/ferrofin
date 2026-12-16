//! The bundles' text against what `JavaScriptInjectorController` generates:
//! every expected string is read off the C# at `4.2.0.0`, line by line
//! (`AppendLine` ends each with `\n` on Linux).

use rstest::rstest;
use serde_json::json;

use super::*;

fn custom(name: &str, script: &str) -> CustomJavaScriptEntry {
    CustomJavaScriptEntry {
        name: name.to_owned(),
        script: script.to_owned(),
        ..CustomJavaScriptEntry::default()
    }
}

fn public(custom: &[CustomJavaScriptEntry]) -> String {
    generate_script(custom, &[], false, false)
}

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
fn json_string_escapes_as_dotnets_default_encoder(#[case] text: &str, #[case] expected: &str) {
    assert_eq!(json_string(text), expected);
}

#[test]
fn an_inline_script_is_parsed_first_and_inserted_under_its_name() {
    let expected = r#"/* User Script: Hello */
(function() { try {
var code = "(function() { try {\nconsole.log(\u0027hi\u0027);\n} catch (e) { console.error(\u0022Error in Injected JavaScript [\\u0022Hello\\u0022]:\u0022, e); } })();\n//# sourceURL=JavaScriptInjector/Hello.js";
try { new Function(code); } catch (e) { if (e instanceof SyntaxError) {
console.error("JavaScript Injector: skipped \u0022Hello\u0022 because it has a syntax error:", e.message); return; } }
var s = document.createElement('script');
s.textContent = code;
document.head.appendChild(s);
} catch (e) { console.error("Error in Injected JavaScript [\u0022Hello\u0022]:", e); } })();
"#;
    assert_eq!(public(&[custom("Hello", "console.log('hi');")]), expected);
}

/// A syntax error is the browser's to find (`new Function`): the server
/// carries the script as it is.
#[test]
fn a_script_with_a_syntax_error_is_carried_for_the_browser_to_report() {
    let expected = r#"/* User Script: Broken */
(function() { try {
var code = "(function() { try {\nfunction (\n} catch (e) { console.error(\u0022Error in Injected JavaScript [\\u0022Broken\\u0022]:\u0022, e); } })();\n//# sourceURL=JavaScriptInjector/Broken.js";
try { new Function(code); } catch (e) { if (e instanceof SyntaxError) {
console.error("JavaScript Injector: skipped \u0022Broken\u0022 because it has a syntax error:", e.message); return; } }
var s = document.createElement('script');
s.textContent = code;
document.head.appendChild(s);
} catch (e) { console.error("Error in Injected JavaScript [\u0022Broken\u0022]:", e); } })();
"#;
    assert_eq!(public(&[custom("Broken", "function (")]), expected);
}

#[test]
fn a_module_is_inserted_as_a_module_script() {
    let entry = CustomJavaScriptEntry {
        module: true,
        ..custom("Mod", "export const x = 1;")
    };
    let expected = r#"/* Module Script: Mod */
(function() { try {
var s = document.createElement('script');
s.type = 'module';
s.textContent = "export const x = 1;";
document.head.appendChild(s);
} catch (e) { console.error('Error loading script:', e); } })();
"#;
    assert_eq!(public(&[entry]), expected);
}

#[test]
fn a_plugin_entry_is_named_with_its_plugin() {
    let entry = PluginJavaScriptEntry {
        entry: custom("P", "a();"),
        plugin_name: "Plug".to_owned(),
        ..PluginJavaScriptEntry::default()
    };
    let expected = r#"/* Plugin Script: P (from Plug) */
(function() { try {
var code = "(function() { try {\na();\n} catch (e) { console.error(\u0022Error in Plugin JavaScript [\\u0022P\\u0022 from \\u0022Plug\\u0022]:\u0022, e); } })();\n//# sourceURL=JavaScriptInjector/P.js";
try { new Function(code); } catch (e) { if (e instanceof SyntaxError) {
console.error("JavaScript Injector: skipped \u0022P\u0022 because it has a syntax error:", e.message); return; } }
var s = document.createElement('script');
s.textContent = code;
document.head.appendChild(s);
} catch (e) { console.error("Error in Plugin JavaScript [\u0022P\u0022 from \u0022Plug\u0022]:", e); } })();
"#;
    assert_eq!(generate_script(&[], &[entry], false, false), expected);
}

fn external(src: &str) -> CustomJavaScriptEntry {
    CustomJavaScriptEntry {
        src: src.to_owned(),
        ..custom("Ext", "")
    }
}

const EXTERNAL_BLOCK: &str = r#"/* External Script: Ext */
(function() { try {
var s = document.createElement('script');
s.src = "SRC";
document.head.appendChild(s);
} catch (e) { console.error('Error loading script:', e); } })();
"#;

#[test]
fn a_path_on_this_server_loads_whatever_the_external_setting() {
    let expected = EXTERNAL_BLOCK.replace("SRC", "/web/x.js");
    assert_eq!(public(&[external("  /web/x.js ")]), expected);
    assert_eq!(
        generate_script(&[external("/web/x.js")], &[], true, false),
        expected
    );
}

#[test]
fn an_external_url_loads_only_with_the_setting_on() {
    let entry = external("https://example.com/a.js");
    assert_eq!(
        public(std::slice::from_ref(&entry)),
        "console.warn('JavaScript Injector: skipped external script URL (enable \"Allow \
         external script URLs\" in the plugin settings to load it)', \"Ext\");\n"
    );
    assert_eq!(
        generate_script(&[entry], &[], true, false),
        EXTERNAL_BLOCK.replace("SRC", "https://example.com/a.js")
    );
}

#[test]
fn an_invalid_url_is_reported_by_name_and_skipped() {
    assert_eq!(
        generate_script(&[external("//evil.example/x.js")], &[], true, false),
        "console.error('JavaScript Injector: skipped script with invalid src', \"Ext\");\n"
    );
}

#[test]
fn a_blank_script_adds_nothing() {
    let module = CustomJavaScriptEntry {
        module: true,
        ..custom("Mod", " \n")
    };
    assert_eq!(public(&[custom("Blank", "  \t\n"), module]), "");
}

#[test]
fn names_are_made_safe_for_the_comment_and_the_source_url() {
    let name = "a*/b\r\nc 🎬é";
    assert_eq!(safe_comment(name), "a* /b  c 🎬é");
    assert_eq!(safe_source_url_name(name), "a__b__c");
    assert_eq!(safe_source_url_name("__My-Script.v2__"), "My-Script.v2");
    assert_eq!(safe_source_url_name("🎬"), "script");
    assert_eq!(safe_source_url_name(""), "script");
}

#[rstest]
#[case::root_path("/web/x.js", true)]
#[case::trimmed("  /a.js  ", true)]
#[case::protocol_relative("//evil.example/x.js", false)]
#[case::backslash_relative("/\\evil.example", false)]
#[case::https("https://example.com/a.js", true)]
#[case::http("http://example.com", true)]
#[case::upper_case_scheme("HTTPS://EXAMPLE.COM/A.JS", true)]
#[case::ftp("ftp://example.com/a.js", false)]
#[case::javascript("javascript:alert(1)", false)]
#[case::data("data:text/javascript,1", false)]
#[case::relative("example.com/a.js", false)]
#[case::no_host("https://", false)]
#[case::control_character("/a\u{7}b.js", false)]
#[case::c1_control("/a\u{85}b.js", false)]
fn is_valid_src_is_upstreams(#[case] src: &str, #[case] valid: bool) {
    assert_eq!(is_valid_src(src), valid, "{src:?}");
}

#[test]
fn is_valid_src_takes_at_most_2000_utf16_units() {
    let path = |len: usize| format!("/{}", "a".repeat(len - 1));
    assert!(is_valid_src(&path(2000)));
    assert!(!is_valid_src(&path(2001)));
    // An emoji is two UTF-16 units, as a C# string counts it.
    assert!(!is_valid_src(&format!("/{}🎬", "a".repeat(1998))));
}

#[rstest]
#[case("/a.js", false)]
#[case(" /a.js", false)]
#[case("https://example.com/a.js", true)]
#[case("a.js", true)]
fn is_external_src_is_upstreams(#[case] src: &str, #[case] external: bool) {
    assert_eq!(is_external_src(src), external);
}

#[test]
fn bundles_split_enabled_scripts_by_sign_in_and_put_the_admins_first() {
    let config = json!({
        "CustomJavaScripts": [
            { "Name": "Pub", "Script": "pub();" },
            { "Name": "Off", "Script": "off();", "Enabled": false },
            { "Name": "Priv", "Script": "priv();", "RequiresAuthentication": true },
        ],
        "PluginJavaScripts": [
            { "Name": "FromPlugin", "Script": "plug();", "PluginName": "X" },
        ],
    });
    let (public, private) = bundles(&serde_json::to_vec(&config).expect("json"));
    let labels = |bundle: &str| {
        bundle
            .lines()
            .filter(|line| line.starts_with("/* "))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(&public),
        [
            "/* User Script: Pub */",
            "/* Plugin Script: FromPlugin (from X) */"
        ]
    );
    assert_eq!(labels(&private), ["/* User Script: Priv */"]);
    assert!(!public.contains("off()"), "a disabled script is absent");
}

/// List elements are stored as posted, so an entry may hold a member of the
/// wrong kind; it is skipped, and the others still run.
#[test]
fn an_entry_of_the_wrong_shape_is_skipped() {
    let config = json!({
        "CustomJavaScripts": [
            { "Name": "Bad", "Script": "bad();", "Module": "yes" },
            { "Name": "Good", "Script": "good();" },
        ],
    });
    let (public, _) = bundles(&serde_json::to_vec(&config).expect("json"));
    assert!(public.starts_with("/* User Script: Good */"), "{public}");
    assert!(!public.contains("bad()"));
}

#[test]
fn an_empty_or_unreadable_configuration_bundles_as_upstream_does() {
    assert_eq!(bundles(b"{}"), (String::new(), String::new()));
    let not_loaded = CONFIGURATION_NOT_LOADED.to_owned();
    assert_eq!(bundles(b"not json"), (not_loaded.clone(), not_loaded));
}

/// A name with a quote, a comment end, a line break and an emoji reaches the
/// output only as a JSON-escaped literal, a made-safe comment or a made-safe
/// `sourceURL`, as upstream writes it.
const HOSTILE: &str = "Q\"*/\n🎬";

#[test]
fn a_hostile_name_cannot_break_out_of_an_inline_script() {
    let expected = r#"/* User Script: Q"* / 🎬 */
(function() { try {
var code = "(function() { try {\nx();\n} catch (e) { console.error(\u0022Error in Injected JavaScript [\\u0022Q\\u0022*/\\n\\uD83C\\uDFAC\\u0022]:\u0022, e); } })();\n//# sourceURL=JavaScriptInjector/Q.js";
try { new Function(code); } catch (e) { if (e instanceof SyntaxError) {
console.error("JavaScript Injector: skipped \u0022Q\u0022*/\n\uD83C\uDFAC\u0022 because it has a syntax error:", e.message); return; } }
var s = document.createElement('script');
s.textContent = code;
document.head.appendChild(s);
} catch (e) { console.error("Error in Injected JavaScript [\u0022Q\u0022*/\n\uD83C\uDFAC\u0022]:", e); } })();
"#;
    assert_eq!(public(&[custom(HOSTILE, "x();")]), expected);
}

#[test]
fn a_hostile_name_cannot_break_out_of_an_external_script_or_its_messages() {
    let entry = CustomJavaScriptEntry {
        src: "/a.js".to_owned(),
        ..custom(HOSTILE, "")
    };
    let expected = r#"/* External Script: Q"* / 🎬 */
(function() { try {
var s = document.createElement('script');
s.src = "/a.js";
document.head.appendChild(s);
} catch (e) { console.error('Error loading script:', e); } })();
"#;
    assert_eq!(public(&[entry]), expected);
    let invalid = CustomJavaScriptEntry {
        src: "//x".to_owned(),
        ..custom(HOSTILE, "")
    };
    assert_eq!(
        public(&[invalid]),
        "console.error('JavaScript Injector: skipped script with invalid src', \
         \"Q\\u0022*/\\n\\uD83C\\uDFAC\");\n"
    );
}

#[test]
fn a_hostile_plugin_name_is_made_safe_too() {
    let entry = PluginJavaScriptEntry {
        entry: custom("P", "p();"),
        plugin_name: HOSTILE.to_owned(),
        ..PluginJavaScriptEntry::default()
    };
    let bundle = generate_script(&[], &[entry], false, false);
    assert!(
        bundle.starts_with("/* Plugin Script: P (from Q\"* / 🎬) */\n"),
        "{bundle}"
    );
    assert!(
        bundle.ends_with(
            r#"} catch (e) { console.error("Error in Plugin JavaScript [\u0022P\u0022 from \u0022Q\u0022*/\n\uD83C\uDFAC\u0022]:", e); } })();
"#
        ),
        "{bundle}"
    );
}

/// A save stores `null` for any member (the plugin manager's bind accepts it),
/// which reads as the member's default instead of emptying both bundles.
#[test]
fn a_null_top_level_member_reads_as_its_default() {
    let config = json!({
        "AllowExternalScriptUrls": null,
        "CustomJavaScripts": [{ "Name": "A", "Script": "a();" }],
        "PluginJavaScripts": null,
    });
    let (public, _) = bundles(&serde_json::to_vec(&config).expect("json"));
    assert!(public.starts_with("/* User Script: A */"), "{public}");
    assert_eq!(
        bundles(br#"{"CustomJavaScripts":null}"#),
        (String::new(), String::new())
    );
}
