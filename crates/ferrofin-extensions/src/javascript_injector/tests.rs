//! The JavaScript Injector extension: its configuration, the save-time
//! sanitizer, its settings page and the page's assets, over the real plugin
//! manager in a temporary directory.

use ferrofin_core::FerrofinPluginManager;
use rstest::rstest;
use serde_json::json;

use super::*;

/// A plugin manager holding only this extension, enabled unless `enabled` is
/// false, its service, and the manager's directory.
async fn service(
    enabled: bool,
) -> (
    JavaScriptInjectorService,
    Arc<FerrofinPluginManager>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let extensions: Vec<Arc<dyn Extension>> = vec![Arc::new(JavaScriptInjectorExtension)];
    let plugins = Arc::new(FerrofinPluginManager::new(
        crate::registered_plugins(&extensions),
        dir.path().to_path_buf(),
    ));
    if !enabled {
        plugins.disable_plugin(EXTENSION_ID).await.expect("disable");
    }
    let service = JavaScriptInjectorService::new(Arc::clone(&plugins) as Arc<dyn PluginManager>);
    (service, plugins, dir)
}

/// A file as `build.rs` vendored it from the pinned upstream revision.
fn vendored(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/javascriptinjector")
            .join(name),
    )
    .expect("vendored file")
}

#[test]
fn the_extension_is_listed_under_the_upstream_guid_and_on_by_default() {
    let descriptor = JavaScriptInjectorExtension.descriptor();
    assert_eq!(
        descriptor.id,
        Uuid::parse_str("f5a34f7b-2e8a-4e6a-a722-3a216a81b374").expect("guid")
    );
    assert_eq!(descriptor.name, "JavaScript Injector");
    assert_eq!(descriptor.version, "4.2.0.0");
    assert!(descriptor.enabled, "owner decision D4: on by default");
    assert_eq!(
        descriptor.configuration_file_name.as_deref(),
        Some("Jellyfin.Plugin.JavaScriptInjector.xml")
    );
}

#[test]
fn the_default_configuration_is_upstreams() {
    let config: serde_json::Value =
        serde_json::from_slice(&JavaScriptInjectorExtension.default_config()).expect("json");
    assert_eq!(
        config,
        json!({
            "CustomJavaScripts": [],
            "PluginJavaScripts": [],
            "DisableScriptInjectionMiddleware": false,
            "AllowExternalScriptUrls": false,
        })
    );
}

#[test]
fn an_entry_missing_members_reads_back_at_upstreams_defaults() {
    let entry: PluginJavaScriptEntry = serde_json::from_value(json!({"Id": "x"})).expect("entry");
    assert_eq!(entry.entry.name, "My Custom Script");
    assert!(entry.entry.enabled);
    assert!(!entry.entry.module);
    assert!(!entry.entry.requires_authentication);
    assert_eq!(entry.id, "x");
}

#[test]
fn the_settings_page_is_upstreams_and_in_the_menu_as_js_injector() {
    let pages = JavaScriptInjectorExtension.config_pages();
    assert_eq!(pages.len(), 1);
    let page = &pages[0];
    assert_eq!(page.name, "JavaScript Injector");
    assert!(page.enable_in_main_menu);
    assert_eq!(page.display_name.as_deref(), Some("JS Injector"));
    assert_eq!(page.menu_icon.as_deref(), Some("code"));
    let html = String::from_utf8(page.bytes.clone()).expect("utf-8 page");
    assert!(
        html.contains("f5a34f7b-2e8a-4e6a-a722-3a216a81b374"),
        "the vendored page addresses the plugin by its GUID"
    );
}

#[rstest]
#[case::plain("console.log('hi')", "console.log('hi')")]
#[case::tab_newline_return("a\tb\nc\rd", "a\tb\nc\rd")]
#[case::control_characters("a\u{0}b\u{1}c\u{8}d\u{b}e\u{c}f\u{1f}g", "abcdefg")]
#[case::emoji_kept("hi 🎬 there", "hi 🎬 there")]
#[case::bmp_edges("\u{20}\u{d7ff}\u{e000}\u{fffd}", "\u{20}\u{d7ff}\u{e000}\u{fffd}")]
#[case::non_characters_removed("a\u{fffe}b\u{ffff}c", "abc")]
#[case::whitespace_only_kept("   ", "   ")]
#[case::all_removed_is_empty_not_fallback("\u{1}\u{2}", "")]
fn sanitize_keeps_what_xml_can_hold(#[case] input: &str, #[case] expected: &str) {
    assert_eq!(sanitize(input, "fallback"), expected);
}

#[test]
fn sanitize_gives_an_empty_value_its_fallback() {
    assert_eq!(sanitize("", "My Custom Script"), "My Custom Script");
    assert_eq!(sanitize("", ""), "");
}

#[tokio::test]
async fn a_saved_configuration_reads_back_sanitized_with_the_pages_other_members_kept() {
    let (_service, plugins, _dir) = service(true).await;
    let posted = json!({
        "CustomJavaScripts": [
            {
                "Name": "Ba\u{1}nner 🎬",
                "Script": "alert(1)\u{0};",
                "Src": "",
                "Module": false,
                "Enabled": true,
                "RequiresAuthentication": false,
            },
            {
                "Name": "",
                "Script": null,
                "Src": "/web/x.js",
                "Module": true,
                "Enabled": false,
                "RequiresAuthentication": true,
                "Extra": 1,
            },
        ],
        "PluginJavaScripts": [
            {
                "Name": "From a plugin",
                "Script": "void 0",
                "Src": "",
                "Module": false,
                "Enabled": false,
                "RequiresAuthentication": false,
                "Id": "id\u{2}1",
                "PluginId": "p",
                "PluginName": "P",
                "PluginVersion": "1.0",
            },
        ],
        "DisableScriptInjectionMiddleware": true,
        "AllowExternalScriptUrls": true,
    });
    plugins
        .set_plugin_configuration(EXTENSION_ID, serde_json::to_vec(&posted).expect("json"))
        .await
        .expect("save");
    let raw = plugins
        .get_plugin_configuration(EXTENSION_ID)
        .await
        .expect("read");
    let document: serde_json::Value = serde_json::from_slice(&raw).expect("json");
    assert_eq!(
        document["CustomJavaScripts"][1]["Extra"],
        json!(1),
        "a member the entry class does not declare is kept, as every plugin's list elements are"
    );
    let stored: JavaScriptInjectorConfig = serde_json::from_slice(&raw).expect("config");

    let first = &stored.custom_java_scripts[0];
    assert_eq!(first.name, "Banner 🎬");
    assert_eq!(first.script, "alert(1);");
    let second = &stored.custom_java_scripts[1];
    assert_eq!(
        second.name, "My Custom Script",
        "an empty name gets the default"
    );
    assert_eq!(
        second.script, "",
        "a null script is the setter's empty string"
    );
    assert_eq!(second.src, "/web/x.js");
    assert!(second.module && !second.enabled && second.requires_authentication);

    let plugin = &stored.plugin_java_scripts[0];
    assert_eq!(plugin.id, "id1");
    assert_eq!(plugin.entry.name, "From a plugin");
    assert!(!plugin.entry.enabled, "an admin's switch-off is kept");
    assert!(stored.disable_script_injection_middleware);
    assert!(stored.allow_external_script_urls);
}

#[test]
fn the_save_hook_gives_omitted_members_upstreams_initial_values() {
    // Upstream binds each entry to its class, whose initializers fill what the
    // body leaves out; the page reads the stored entries as they are.
    let mut config = json!({
        "CustomJavaScripts": [{ "Script": "void 0" }],
        "PluginJavaScripts": [{ "Name": "From a plugin" }],
    })
    .as_object()
    .expect("object")
    .clone();
    sanitize_saved_config(&mut config);
    assert_eq!(
        config["CustomJavaScripts"][0],
        json!({
            "Name": "My Custom Script",
            "Script": "void 0",
            "Src": "",
            "Module": false,
            "Enabled": true,
            "RequiresAuthentication": false,
        })
    );
    assert_eq!(
        config["PluginJavaScripts"][0],
        json!({
            "Name": "From a plugin",
            "Script": "",
            "Src": "",
            "Module": false,
            "Enabled": true,
            "RequiresAuthentication": false,
            "Id": "",
            "PluginId": "",
            "PluginName": "",
            "PluginVersion": "",
        })
    );
}

#[test]
fn the_save_hook_leaves_a_document_without_lists_alone() {
    let mut config = serde_json::Map::new();
    config.insert("AllowExternalScriptUrls".to_owned(), json!(true));
    config.insert("CustomJavaScripts".to_owned(), json!("not a list"));
    let before = config.clone();
    sanitize_saved_config(&mut config);
    assert_eq!(config, before);
}

#[rstest]
#[case::codemirror_js("codemirror.min.js", "application/javascript")]
#[case::codemirror_css("codemirror.min.css", "text/css")]
#[case::javascript("javascript.min.js", "application/javascript")]
#[case::matchbrackets("matchbrackets.min.js", "application/javascript")]
#[case::closebrackets("closebrackets.min.js", "application/javascript")]
#[case::active_line("active-line.min.js", "application/javascript")]
#[case::material_darker("material-darker.min.css", "text/css")]
#[case::lint_js("lint.min.js", "application/javascript")]
#[case::lint_css("lint.min.css", "text/css")]
#[case::javascript_lint("javascript-lint.min.js", "application/javascript")]
#[case::jshint("jshint.min.js", "application/javascript")]
#[tokio::test]
async fn each_vendored_editor_file_is_served_for_a_year(
    #[case] name: &str,
    #[case] content_type: &str,
) {
    let (service, _plugins, _dir) = service(true).await;
    let asset = service
        .page_asset(&format!("vendor/{name}"))
        .await
        .expect("listed asset");
    assert_eq!(asset.bytes, vendored(name), "served as vendored");
    assert_eq!(asset.content_type, content_type);
    assert_eq!(asset.cache_control, "public, max-age=31536000, immutable");
}

#[rstest]
#[case::unknown("vendor/other.js")]
#[case::case_differs("vendor/CodeMirror.min.js")]
#[case::traversal("vendor/../configPage.html")]
#[case::page_itself("Configuration/configPage.html")]
#[case::no_prefix("codemirror.min.js")]
#[case::empty("")]
#[tokio::test]
async fn any_other_path_is_not_an_asset(#[case] path: &str) {
    let (service, _plugins, _dir) = service(true).await;
    assert_eq!(service.page_asset(path).await, None);
}

#[tokio::test]
async fn the_stylesheet_is_served_for_revalidation() {
    let (service, _plugins, _dir) = service(true).await;
    let asset = service
        .page_asset("Configuration/configPage.css")
        .await
        .expect("stylesheet");
    assert_eq!(asset.bytes, vendored("configPage.css"));
    assert_eq!(asset.content_type, "text/css");
    assert_eq!(asset.cache_control, "no-cache");
}

#[tokio::test]
async fn a_disabled_plugin_serves_no_asset_until_enabled_again() {
    let (service, plugins, _dir) = service(false).await;
    assert_eq!(service.page_asset("vendor/lint.min.css").await, None);
    assert_eq!(
        service.page_asset("Configuration/configPage.css").await,
        None
    );
    plugins.enable_plugin(EXTENSION_ID).await.expect("enable");
    assert!(service.page_asset("vendor/lint.min.css").await.is_some());
}

#[tokio::test]
async fn the_dashboard_lists_the_page_as_js_injector_with_its_icon() {
    let (_service, plugins, _dir) = service(true).await;
    let pages = plugins.get_configuration_pages().await.expect("pages");
    let page = pages
        .iter()
        .find(|page| page.plugin_id == Some(EXTENSION_ID))
        .expect("listed");
    assert_eq!(page.name, "JavaScript Injector");
    assert_eq!(page.display_name.as_deref(), Some("JS Injector"));
    assert_eq!(page.menu_icon.as_deref(), Some("code"));
    assert!(page.enable_in_main_menu);
}

/// B8: the bundles are kept from the first request until a save through the
/// plugin manager (its `PluginConfigurationChanged`), which applies from the
/// next request with no restart.
#[tokio::test]
async fn the_bundles_follow_each_save_and_are_kept_between_saves() {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = ferrofin_core::event_manager::FerrofinEventManager::new();
    let extensions: Vec<Arc<dyn Extension>> = vec![Arc::new(JavaScriptInjectorExtension)];
    let plugins: Arc<dyn PluginManager> = Arc::new(
        FerrofinPluginManager::new(
            crate::registered_plugins(&extensions),
            dir.path().to_path_buf(),
        )
        .with_events(Arc::new(events.clone())),
    );
    let service = Arc::new(JavaScriptInjectorService::new(Arc::clone(&plugins)));
    subscribe(&events, &service);
    let save = |config: serde_json::Value| {
        let plugins = Arc::clone(&plugins);
        async move {
            plugins
                .set_plugin_configuration(EXTENSION_ID, serde_json::to_vec(&config).expect("json"))
                .await
                .expect("save");
        }
    };
    let bundle = |private| {
        let service = Arc::clone(&service);
        async move {
            service
                .script_bundle(private)
                .await
                .expect("enabled")
                .to_string()
        }
    };

    assert_eq!(bundle(false).await, "", "nothing saved yet");
    save(json!({ "CustomJavaScripts": [
        { "Name": "One", "Script": "one();" },
        { "Name": "Mine", "Script": "mine();", "RequiresAuthentication": true },
    ]}))
    .await;
    assert!(bundle(false).await.contains("one();"));
    assert!(!bundle(false).await.contains("mine();"));
    assert!(bundle(true).await.contains("mine();"));

    // An edit behind the server's back is not seen: the bundle is kept.
    std::fs::write(
        dir.path()
            .join(EXTENSION_ID.to_string())
            .join("config.json"),
        br#"{"CustomJavaScripts":[{"Name":"Edited","Script":"edited();"}]}"#,
    )
    .expect("edit on disk");
    assert!(bundle(false).await.contains("one();"), "kept");

    save(json!({ "CustomJavaScripts": [
        { "Name": "One", "Script": "one();", "Enabled": false },
        { "Name": "Two", "Script": "two();" },
    ]}))
    .await;
    let public = bundle(false).await;
    assert!(public.contains("two();"), "{public}");
    assert!(!public.contains("one();"), "a disabled script is absent");
}

#[tokio::test]
async fn a_disabled_plugin_serves_no_bundle_until_enabled_again() {
    let (service, plugins, _dir) = service(false).await;
    assert!(service.script_bundle(false).await.is_none());
    assert!(service.script_bundle(true).await.is_none());
    plugins.enable_plugin(EXTENSION_ID).await.expect("enable");
    assert_eq!(service.script_bundle(false).await.as_deref(), Some(""));
}

/// The enabled flag is read before the kept bundles, so disabling the plugin
/// hides bundles already built, and enabling it serves them again.
#[tokio::test]
async fn disabling_the_plugin_hides_bundles_already_built() {
    let (service, plugins, _dir) = service(true).await;
    plugins
        .set_plugin_configuration(
            EXTENSION_ID,
            br#"{"CustomJavaScripts":[{"Name":"A","Script":"a();"}]}"#.to_vec(),
        )
        .await
        .expect("save");
    let bundle = service.script_bundle(false).await.expect("enabled");
    assert!(bundle.contains("a();"), "{bundle}");
    plugins.disable_plugin(EXTENSION_ID).await.expect("disable");
    assert!(service.script_bundle(false).await.is_none());
    assert!(service.script_bundle(true).await.is_none());
    plugins.enable_plugin(EXTENSION_ID).await.expect("enable");
    assert_eq!(service.script_bundle(false).await, Some(bundle));
}

/// A configuration that cannot be read answers upstream's "not loaded"
/// comment and is not kept, so the next request reads it again.
#[tokio::test]
async fn an_unreadable_configuration_is_not_kept() {
    let (service, _plugins, dir) = service(true).await;
    let path = dir
        .path()
        .join(EXTENSION_ID.to_string())
        .join("config.json");
    std::fs::create_dir_all(&path).expect("a directory where the file goes");
    assert_eq!(
        service.script_bundle(false).await.as_deref(),
        Some(bundle::CONFIGURATION_NOT_LOADED)
    );
    std::fs::remove_dir(&path).expect("remove the directory");
    std::fs::write(
        &path,
        br#"{"CustomJavaScripts":[{"Name":"A","Script":"a();"}]}"#,
    )
    .expect("write");
    let bundle = service.script_bundle(false).await.expect("enabled");
    assert!(bundle.contains("a();"), "read again: {bundle}");
}

/// While enabled the page gets the loader; while disabled only an old block
/// is removed, and a page without one is left alone.
#[tokio::test]
async fn the_index_gets_the_loader_only_while_the_plugin_is_enabled() {
    let (service, plugins, _dir) = service(true).await;
    let page = "<html><body></body></html>";
    let injected = service.rewrite_index(page).await.expect("enabled");
    assert!(injected.contains("public.js?v="), "{injected}");
    plugins.disable_plugin(EXTENSION_ID).await.expect("disable");
    assert_eq!(service.rewrite_index(page).await, None);
    let old = "<html><body><!-- BEGIN JavaScript Injector Plugin -->x<!-- END JavaScript Injector Plugin --></body></html>";
    assert_eq!(
        service.rewrite_index(old).await.as_deref(),
        Some("<html><body></body></html>")
    );
}
