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
fn the_default_configuration_is_upstreams_with_the_logo_switch_on() {
    let config: serde_json::Value =
        serde_json::from_slice(&JavaScriptInjectorExtension.default_config()).expect("json");
    assert_eq!(
        config,
        json!({
            "CustomJavaScripts": [],
            "PluginJavaScripts": [],
            "DisableScriptInjectionMiddleware": false,
            "AllowExternalScriptUrls": false,
            "ReplaceJellyfinLogo": true,
        })
    );
    let stored: JavaScriptInjectorConfig =
        serde_json::from_value(json!({ "CustomJavaScripts": [] })).expect("config");
    assert!(stored.replace_jellyfin_logo, "a configuration without it");
}

/// Ferrofin's checkbox sits right after the "Allow external script URLs"
/// block of the page it serves; the vendored file stays upstream's.
#[test]
fn the_settings_page_has_the_logo_checkbox_after_the_external_urls_block() {
    let html = String::from_utf8(JavaScriptInjectorExtension.config_pages()[0].bytes.clone())
        .expect("utf-8 page");
    let external = html
        .find("id=\"allowExternalUrlsCheckbox\"")
        .expect("anchor");
    let logo = html
        .find("id=\"ferrofinReplaceLogoCheckbox\"")
        .expect("checkbox");
    let scripts = html.find("id=\"scriptsContainer\"").expect("scripts");
    assert!(
        external < logo && logo < scripts,
        "{external} {logo} {scripts}"
    );
    let fragment = html.find("<!-- Ferrofin's own").expect("fragment");
    let between = &html[external..fragment];
    assert_eq!(
        between.matches("<div").count() + 1,
        between.matches("</div>").count(),
        "inserted after the anchor's block closed: {between}"
    );
    assert!(html.contains("<span>Replace Jellyfin logo</span>"));
    let vendored = String::from_utf8(vendored("configPage.html")).expect("utf-8");
    assert!(!vendored.contains("ferrofinReplaceLogoCheckbox"));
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

const LOGO: &str = "icon-transparent.baba78f2a106d9baee83.png";

/// The logo is replaced while the plugin is enabled and its switch on, from a
/// fresh configuration on; each save and each change of the enabled flag
/// applies at the next request; any other file is not a logo.
#[tokio::test]
async fn the_logo_follows_the_switch_and_the_enabled_flag() {
    let (service, plugins, _dir) = wired_service();
    let replaced = |logo: Option<WebLogo>| matches!(logo, Some(WebLogo::Replaced(_)));
    assert!(replaced(service.logo_override(LOGO).await), "fresh");
    assert_eq!(
        service
            .logo_override("banner-light.b113d4d1c6c07fcb73f0.png")
            .await,
        None
    );

    let save = |replace: bool| {
        let plugins = Arc::clone(&plugins);
        async move {
            let config = json!({ "CustomJavaScripts": [], "ReplaceJellyfinLogo": replace });
            plugins
                .set_plugin_configuration(EXTENSION_ID, serde_json::to_vec(&config).expect("json"))
                .await
                .expect("save");
        }
    };
    save(false).await;
    assert_eq!(service.logo_override(LOGO).await, Some(WebLogo::Kept));
    save(true).await;
    assert!(replaced(service.logo_override(LOGO).await));

    plugins.disable_plugin(EXTENSION_ID).await.expect("disable");
    assert_eq!(service.logo_override(LOGO).await, Some(WebLogo::Kept));
    plugins.enable_plugin(EXTENSION_ID).await.expect("enable");
    assert!(replaced(service.logo_override(LOGO).await));
}

/// A configuration saved before the switch existed replaces the logo.
#[tokio::test]
async fn a_configuration_without_the_switch_replaces_the_logo() {
    let (service, _plugins, dir) = service(true).await;
    let path = dir.path().join(EXTENSION_ID.to_string());
    std::fs::create_dir_all(&path).expect("dir");
    std::fs::write(
        path.join("config.json"),
        br#"{"CustomJavaScripts":[],"AllowExternalScriptUrls":true}"#,
    )
    .expect("write");
    assert!(matches!(
        service.logo_override(LOGO).await,
        Some(WebLogo::Replaced(_))
    ));
}

/// A save stores `null` for any member: one there, the switch's own
/// included, still replaces the logo.
#[tokio::test]
async fn null_members_still_replace_the_logo() {
    let (service, _plugins, dir) = service(true).await;
    let path = dir.path().join(EXTENSION_ID.to_string());
    std::fs::create_dir_all(&path).expect("dir");
    std::fs::write(
        path.join("config.json"),
        br#"{"CustomJavaScripts":null,"PluginJavaScripts":null,"ReplaceJellyfinLogo":null}"#,
    )
    .expect("write");
    assert!(matches!(
        service.logo_override(LOGO).await,
        Some(WebLogo::Replaced(_))
    ));
}

/// A switch that cannot be parsed (a hand-edited `config.json`) keeps
/// Jellyfin's logo until the next save, as the bundles keep theirs.
#[tokio::test]
async fn an_unparseable_switch_keeps_jellyfins_logo_until_the_next_save() {
    let (service, plugins, dir) = wired_service();
    let path = dir.path().join(EXTENSION_ID.to_string());
    std::fs::create_dir_all(&path).expect("dir");
    std::fs::write(path.join("config.json"), br#"{"ReplaceJellyfinLogo":"x"}"#).expect("write");
    assert_eq!(service.logo_override(LOGO).await, Some(WebLogo::Kept));
    std::fs::write(path.join("config.json"), br#"{"ReplaceJellyfinLogo":true}"#).expect("write");
    assert_eq!(
        service.logo_override(LOGO).await,
        Some(WebLogo::Kept),
        "kept"
    );
    plugins
        .set_plugin_configuration(EXTENSION_ID, br#"{"ReplaceJellyfinLogo":true}"#.to_vec())
        .await
        .expect("save");
    assert!(matches!(
        service.logo_override(LOGO).await,
        Some(WebLogo::Replaced(_))
    ));
}

/// A configuration that cannot be read keeps Jellyfin's logo and is read
/// again at the next request.
#[tokio::test]
async fn an_unreadable_configuration_keeps_jellyfins_logo_until_read() {
    let (service, _plugins, dir) = service(true).await;
    let path = dir
        .path()
        .join(EXTENSION_ID.to_string())
        .join("config.json");
    std::fs::create_dir_all(&path).expect("a directory where the file goes");
    assert_eq!(service.logo_override(LOGO).await, Some(WebLogo::Kept));
    std::fs::remove_dir(&path).expect("remove the directory");
    std::fs::write(&path, br#"{"ReplaceJellyfinLogo":true}"#).expect("write");
    assert!(matches!(
        service.logo_override(LOGO).await,
        Some(WebLogo::Replaced(_))
    ));
}

/// The service over a plugin manager with its event bus, subscribed as the
/// composition root subscribes it, and the manager's directory.
fn wired_service() -> (
    Arc<JavaScriptInjectorService>,
    Arc<dyn PluginManager>,
    tempfile::TempDir,
) {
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
    (service, plugins, dir)
}

/// The saved `PluginJavaScripts`.
async fn plugin_scripts(plugins: &Arc<dyn PluginManager>) -> Vec<serde_json::Value> {
    let config = plugins
        .get_plugin_configuration(EXTENSION_ID)
        .await
        .expect("read");
    let config: serde_json::Value = serde_json::from_slice(&config).expect("json");
    config["PluginJavaScripts"]
        .as_array()
        .expect("list")
        .clone()
}

/// A registration from the extension `ext`.
fn registration(id: &str, script: &str) -> ScriptRegistration {
    ScriptRegistration {
        id: id.into(),
        name: format!("Script {id}"),
        script: script.into(),
        plugin_id: "ext".into(),
        plugin_name: "Extension".into(),
        ..ScriptRegistration::default()
    }
}

/// B17: a registered script is saved through the plugin manager (its save
/// hook sanitizes it) and served in the bundle `requires_authentication`
/// selects, from the next request.
#[tokio::test]
async fn a_registered_script_is_saved_and_served_in_its_bundle() {
    let (service, plugins, _dir) = wired_service();
    assert_eq!(&*service.script_bundle(false).await.expect("enabled"), "");
    service
        .register_script(ScriptRegistration {
            name: "Public\u{1}".into(),
            plugin_version: Some("1.2".into()),
            ..registration("pub", "everyone();")
        })
        .await
        .expect("register");
    service
        .register_script(ScriptRegistration {
            requires_authentication: true,
            ..registration("priv", "signedIn();")
        })
        .await
        .expect("register");

    let scripts = plugin_scripts(&plugins).await;
    assert_eq!(scripts.len(), 2);
    assert_eq!(
        scripts[0],
        json!({
            "Name": "Public",
            "Script": "everyone();",
            "Src": "",
            "Module": false,
            "Enabled": true,
            "RequiresAuthentication": false,
            "Id": "pub",
            "PluginId": "ext",
            "PluginName": "Extension",
            "PluginVersion": "1.2",
        })
    );
    let public = service.script_bundle(false).await.expect("enabled");
    let private = service.script_bundle(true).await.expect("enabled");
    assert!(public.contains("everyone();") && !public.contains("signedIn();"));
    assert!(private.contains("signedIn();") && !private.contains("everyone();"));
}

#[tokio::test]
async fn registering_an_id_again_updates_its_script() {
    let (service, plugins, _dir) = wired_service();
    service
        .register_script(registration("one", "first();"))
        .await
        .expect("register");
    service
        .register_script(registration("one", "second();"))
        .await
        .expect("register");
    let scripts = plugin_scripts(&plugins).await;
    assert_eq!(scripts.len(), 1);
    assert_eq!(scripts[0]["Script"], "second();");
    let public = service.script_bundle(false).await.expect("enabled");
    assert!(public.contains("second();") && !public.contains("first();"));
}

#[tokio::test]
async fn a_refused_registration_saves_nothing() {
    let (service, plugins, dir) = wired_service();
    let refused = service
        .register_script(registration(" ", "x();"))
        .await
        .expect_err("refused");
    assert!(
        matches!(&refused, ServiceError::InvalidInput(message) if message == "Script ID is required"),
        "{refused:?}"
    );
    assert_eq!(
        plugin_scripts(&plugins).await,
        Vec::<serde_json::Value>::new()
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).expect("dir").count(),
        0,
        "no configuration written"
    );
}

#[tokio::test]
async fn unregistering_reports_what_it_removed() {
    let (service, plugins, _dir) = wired_service();
    for (id, plugin) in [("a", "ext"), ("b", "ext"), ("c", "other")] {
        service
            .register_script(ScriptRegistration {
                plugin_id: plugin.into(),
                ..registration(id, &format!("{id}();"))
            })
            .await
            .expect("register");
    }
    assert!(service.unregister_script("a").await.expect("unregister"));
    assert!(!service.unregister_script("a").await.expect("unregister"));
    assert!(!service.unregister_script(" ").await.expect("blank"));
    assert_eq!(
        service
            .unregister_plugin_scripts("ext")
            .await
            .expect("plugin"),
        1
    );
    assert_eq!(
        service
            .unregister_plugin_scripts("ext")
            .await
            .expect("plugin"),
        0
    );
    assert_eq!(
        service.unregister_plugin_scripts("").await.expect("blank"),
        0
    );
    let scripts = plugin_scripts(&plugins).await;
    assert_eq!(scripts.len(), 1);
    assert_eq!(scripts[0]["Id"], "c");
    let public = service.script_bundle(false).await.expect("enabled");
    assert!(public.contains("c();") && !public.contains("a();") && !public.contains("b();"));
}

/// The settings page posts `PluginJavaScripts` back as it read them, with an
/// administrator's switch changed: that switch is kept.
#[tokio::test]
async fn an_administrators_switch_on_a_registered_script_is_kept() {
    let (service, plugins, _dir) = wired_service();
    service
        .register_script(registration("ext-script", "ext();"))
        .await
        .expect("register");
    let config = plugins
        .get_plugin_configuration(EXTENSION_ID)
        .await
        .expect("read");
    let mut config: serde_json::Value = serde_json::from_slice(&config).expect("json");
    config["PluginJavaScripts"][0]["Enabled"] = json!(false);
    plugins
        .set_plugin_configuration(EXTENSION_ID, serde_json::to_vec(&config).expect("json"))
        .await
        .expect("save");
    assert_eq!(plugin_scripts(&plugins).await[0]["Enabled"], false);
    let public = service.script_bundle(false).await.expect("enabled");
    assert!(!public.contains("ext();"), "{public}");
}

/// Registrations at once all land: each reads, changes and writes the
/// configuration under one lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registrations_at_once_all_land() {
    let (service, plugins, _dir) = wired_service();
    let registrations = (0..8).map(|n| {
        let service = Arc::clone(&service);
        tokio::spawn(async move {
            service
                .register_script(registration(&format!("s{n}"), "x();"))
                .await
        })
    });
    for registered in futures_util::future::join_all(registrations).await {
        registered.expect("task").expect("register");
    }
    let mut ids: Vec<String> = plugin_scripts(&plugins)
        .await
        .iter()
        .map(|script| script["Id"].as_str().expect("id").to_owned())
        .collect();
    ids.sort();
    assert_eq!(ids, (0..8).map(|n| format!("s{n}")).collect::<Vec<_>>());
}

/// A plugin manager whose configuration read answers `read` and whose save
/// fails or succeeds as `save_fails` says, counting the saves it took.
struct ScriptedPlugins {
    /// The configuration, or `None` for a read that fails.
    read: Option<Vec<u8>>,
    save_fails: bool,
    saves: std::sync::atomic::AtomicUsize,
}

impl ScriptedPlugins {
    fn new(read: Option<&[u8]>, save_fails: bool) -> Arc<Self> {
        Arc::new(Self {
            read: read.map(<[u8]>::to_vec),
            save_fails,
            saves: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl PluginManager for ScriptedPlugins {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, _id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok(None)
    }
    async fn enable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn disable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn remove_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_plugin_configuration(&self, _id: Uuid) -> Result<Vec<u8>, ServiceError> {
        self.read
            .clone()
            .ok_or_else(|| ServiceError::backend("read plugin config: io"))
    }
    async fn set_plugin_configuration(
        &self,
        _id: Uuid,
        _config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        if self.save_fails {
            return Err(ServiceError::backend("disk full"));
        }
        self.saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn plugin_image(
        &self,
        _id: Uuid,
    ) -> Result<Option<ferrofin_traits::plugins::PluginImage>, ServiceError> {
        Ok(None)
    }
    async fn get_repositories(
        &self,
    ) -> Result<Vec<ferrofin_model::updates::RepositoryInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn set_repositories(
        &self,
        _repositories: Vec<ferrofin_model::updates::RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn list_packages(
        &self,
    ) -> Result<Vec<ferrofin_model::updates::PackageInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

/// A configuration that cannot be read, or not parsed, is an error and
/// nothing is saved; a failed save is returned as the plugin manager gave
/// it.
#[tokio::test]
async fn a_registration_reports_a_configuration_it_cannot_read_or_save() {
    let unreadable = ScriptedPlugins::new(None, false);
    let service = JavaScriptInjectorService::new(Arc::clone(&unreadable) as Arc<dyn PluginManager>);
    let err = service
        .register_script(registration("a", "a();"))
        .await
        .expect_err("unreadable");
    assert!(matches!(err, ServiceError::Backend { .. }), "{err:?}");
    assert!(service.unregister_script("a").await.is_err());
    assert!(service.unregister_plugin_scripts("ext").await.is_err());

    let garbled = ScriptedPlugins::new(Some(b"not json"), false);
    let service = JavaScriptInjectorService::new(Arc::clone(&garbled) as Arc<dyn PluginManager>);
    let err = service
        .register_script(registration("a", "a();"))
        .await
        .expect_err("garbled");
    assert!(
        err.to_string()
            .contains("JavaScript Injector configuration"),
        "{err}"
    );
    assert_eq!(garbled.saves.load(std::sync::atomic::Ordering::SeqCst), 0);

    let full = ScriptedPlugins::new(Some(b"{}"), true);
    let service = JavaScriptInjectorService::new(Arc::clone(&full) as Arc<dyn PluginManager>);
    let err = service
        .register_script(registration("a", "a();"))
        .await
        .expect_err("save failed");
    assert_eq!(
        err.to_string(),
        ServiceError::backend("disk full").to_string()
    );

    // Nothing to remove is not saved.
    let empty = ScriptedPlugins::new(Some(b"{}"), false);
    let service = JavaScriptInjectorService::new(Arc::clone(&empty) as Arc<dyn PluginManager>);
    assert!(!service.unregister_script("a").await.expect("unregister"));
    assert_eq!(
        service
            .unregister_plugin_scripts("ext")
            .await
            .expect("plugin"),
        0
    );
    assert_eq!(empty.saves.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// A blank id matches nothing, not even an entry the save hook gave a blank
/// `Id` or `PluginId`.
#[tokio::test]
async fn a_blank_id_removes_nothing() {
    let (service, plugins, _dir) = wired_service();
    plugins
        .set_plugin_configuration(
            EXTENSION_ID,
            serde_json::to_vec(&json!({ "PluginJavaScripts": [
                    { "Name": "Blank", "Script": "b();" },
                    { "Name": "Spaces", "Script": "s();", "Id": " ", "PluginId": " " },
                ] }))
            .expect("json"),
        )
        .await
        .expect("save");
    assert_eq!(plugin_scripts(&plugins).await[0]["Id"], "");
    assert_eq!(plugin_scripts(&plugins).await[1]["Id"], " ");
    // `IsNullOrWhiteSpace`, not only empty.
    assert!(!service.unregister_script("").await.expect("blank"));
    assert!(!service.unregister_script(" ").await.expect("blank"));
    assert_eq!(
        service.unregister_plugin_scripts(" ").await.expect("blank"),
        0
    );
    assert_eq!(
        service.unregister_plugin_scripts("").await.expect("blank"),
        0
    );
    assert_eq!(plugin_scripts(&plugins).await.len(), 2);
}

/// A registration and a removal change only `PluginJavaScripts`: the
/// administrator's scripts and settings stay as saved.
#[tokio::test]
async fn registrations_leave_the_rest_of_the_configuration_alone() {
    let (service, plugins, _dir) = wired_service();
    let admin = json!({
        "CustomJavaScripts": [{ "Name": "Mine", "Script": "mine();", "Enabled": false }],
        "AllowExternalScriptUrls": true,
        "DisableScriptInjectionMiddleware": true,
    });
    plugins
        .set_plugin_configuration(EXTENSION_ID, serde_json::to_vec(&admin).expect("json"))
        .await
        .expect("save");
    let read = || {
        let plugins = Arc::clone(&plugins);
        async move {
            let config = plugins
                .get_plugin_configuration(EXTENSION_ID)
                .await
                .expect("read");
            let mut config: serde_json::Value = serde_json::from_slice(&config).expect("json");
            config
                .as_object_mut()
                .expect("object")
                .remove("PluginJavaScripts");
            config
        }
    };
    let before = read().await;
    assert_eq!(before["AllowExternalScriptUrls"], true);
    service
        .register_script(registration("ext-script", "ext();"))
        .await
        .expect("register");
    assert_eq!(read().await, before);
    assert!(
        service
            .unregister_script("ext-script")
            .await
            .expect("unregister")
    );
    assert_eq!(read().await, before);
}

/// Unlike upstream, where a disabled plugin is not loaded, a registration
/// made while the plugin is disabled is saved and served once it is enabled.
#[tokio::test]
async fn a_registration_while_disabled_is_served_once_enabled() {
    let (service, plugins, _dir) = service(false).await;
    service
        .register_script(registration("early", "early();"))
        .await
        .expect("register");
    assert_eq!(service.script_bundle(false).await, None);
    plugins.enable_plugin(EXTENSION_ID).await.expect("enable");
    let public = service.script_bundle(false).await.expect("enabled");
    assert!(public.contains("early();"), "{public}");
}

/// The third-party notices every artifact ships (`about.hbs`, rendered into
/// `THIRD-PARTY-NOTICES.txt`, and `contrib/debian/copyright`) name the editor
/// releases vendored here, so a refresh that brings other files fails until
/// they are rewritten for them.
#[test]
fn the_third_party_notices_name_the_vendored_editor_releases() {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    let read = |path: &str| {
        std::fs::read(format!("{}/{path}", env!("CARGO_MANIFEST_DIR")))
            .unwrap_or_else(|err| panic!("{path}: {err}"))
    };
    let editor = |name: &str| read(&format!("assets/javascriptinjector/{name}"));
    let codemirror = String::from_utf8(editor("codemirror.min.js")).expect("utf-8");
    assert!(
        codemirror.contains(r#"version="5.65.16""#),
        "codemirror.min.js is not CodeMirror 5.65.16: update the notices"
    );
    // The JSHint build names no version of its own: this is cdnjs's 2.13.6.
    let mut jshint = String::new();
    for byte in sha2::Sha256::digest(editor("jshint.min.js")) {
        let _ = write!(jshint, "{byte:02x}");
    }
    assert_eq!(
        jshint, "6a6964316b924782c0c4c31d6f93ee6e33f8375deaba90aa52eb99cd6715f62b",
        "jshint.min.js is not JSHint 2.13.6: identify its release and the modules it bundles, and update the notices"
    );
    for notices in ["../../about.hbs", "../../contrib/debian/copyright"] {
        let text = String::from_utf8(read(notices)).expect("utf-8");
        for release in ["CodeMirror 5.65.16", "JSHint 2.13.6", "lodash 4.17.21"] {
            assert!(text.contains(release), "{notices} does not name {release}");
        }
    }
}
