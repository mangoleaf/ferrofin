//! The **JavaScript Injector** extension — a compiled-in port of
//! [`Jellyfin-JavaScript-Injector`](https://github.com/n00bcodr/Jellyfin-JavaScript-Injector)
//! (GUID `f5a34f7b-2e8a-4e6a-a722-3a216a81b374`), faithful to upstream
//! `4.2.0.0` (`1bfbce1`).
//!
//! An administrator keeps JavaScript snippets on the plugin's settings page
//! (upstream's own page, with its CodeMirror editor, vendored by `build.rs`),
//! and the web client runs them. Ported surface, grouped here so the whole
//! plugin lives in one place:
//! - [`JavaScriptInjectorExtension`] — the `/Plugins` presentation, the
//!   configuration ([`JavaScriptInjectorConfig`]) and its save-time sanitizer
//!   (upstream's `XmlSanitizer` in the entries' setters), and the settings
//!   page, listed in the dashboard menu as **JS Injector**;
//! - [`JavaScriptInjectorService`] — the settings page's assets behind
//!   `/JavaScriptInjector/vendor/{fileName}` and
//!   `/JavaScriptInjector/Configuration/configPage.css`, and the saved scripts
//!   as the `/JavaScriptInjector/public.js` and `private.js` bundles (the
//!   latter ending with Ferrofin's version script while its branding is on),
//!   kept until the next save ([`subscribe`]), and the web client's `index.html`
//!   with the loader of those bundles added, in the response only (the
//!   [`JavaScriptInjectorManager`] trait; the routes and the `/web` layer stay
//!   in `ferrofin-api` and the server);
//! - the scripts other compiled-in extensions register under "Plugin
//!   Scripts", through the same trait (upstream's
//!   `JavaScriptRegistrationService`), each read, change and save of the
//!   configuration under one lock.

use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::{EventSubscriber, PLUGIN_CONFIGURATION_CHANGED};
use ferrofin_traits::javascript_injector::{
    JavaScriptInjectorManager, ScriptRegistration, WebAsset, WebLogo,
};
use ferrofin_traits::plugins::{PluginConfigPage, PluginDescriptor, PluginManager};
use ferrofin_traits::tasks::ScheduledTask;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Extension, ExtensionContext};

mod branding;
mod bundle;
mod loader;
mod logo;
mod registration;

/// The upstream plugin's GUID (`Plugin.Id`); its settings page addresses the
/// plugin configuration by it.
pub const EXTENSION_ID: Uuid = Uuid::from_u128(0xf5a3_4f7b_2e8a_4e6a_a722_3a21_6a81_b374);

/// The XML file Jellyfin keeps the plugin's configuration in
/// (`plugins/configurations/`), as `/Plugins` reports it.
pub const CONFIGURATION_FILE_NAME: &str = "Jellyfin.Plugin.JavaScriptInjector.xml";

/// The settings page's name (`GetPages`: the plugin's `Name`).
const SETTINGS_PAGE_NAME: &str = "JavaScript Injector";

/// The name an entry gets when it has none (`CustomJavaScriptEntry.Name`'s
/// default and its setter's fallback).
const DEFAULT_SCRIPT_NAME: &str = "My Custom Script";

/// An entry member's initial value in upstream's classes.
enum Member {
    /// A text member, whose setter calls `XmlSanitizer.Sanitize` with this
    /// fallback (also its initializer).
    Text(&'static str),
    /// A flag with this initializer.
    Flag(bool),
}

/// `CustomJavaScriptEntry`'s members.
static ENTRY_MEMBERS: [(&str, Member); 6] = [
    ("Name", Member::Text(DEFAULT_SCRIPT_NAME)),
    ("Script", Member::Text("")),
    ("Src", Member::Text("")),
    ("Module", Member::Flag(false)),
    ("Enabled", Member::Flag(true)),
    ("RequiresAuthentication", Member::Flag(false)),
];

/// The members `PluginJavaScriptEntry` adds to [`ENTRY_MEMBERS`].
static PLUGIN_ENTRY_MEMBERS: [(&str, Member); 4] = [
    ("Id", Member::Text("")),
    ("PluginId", Member::Text("")),
    ("PluginName", Member::Text("")),
    ("PluginVersion", Member::Text("")),
];

/// The plugin's configuration (`PluginConfiguration`), in Jellyfin's
/// member names.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct JavaScriptInjectorConfig {
    /// The administrator's scripts, in the order the page lists them.
    pub custom_java_scripts: Vec<CustomJavaScriptEntry>,
    /// The scripts other plugins registered.
    pub plugin_java_scripts: Vec<PluginJavaScriptEntry>,
    /// Upstream's switch from its middleware to its File Transformation
    /// registration. Kept and exported; injection does not read it.
    pub disable_script_injection_middleware: bool,
    /// Whether a script may load from another host (an `http(s)` URL).
    pub allow_external_script_urls: bool,
    /// Ferrofin's own, the "Use Ferrofin branding" checkbox: whether the web
    /// client shows Ferrofin's mark in place of Jellyfin's square logo,
    /// Ferrofin's name where it names this server, and Ferrofin's release
    /// version where it shows the server's. A configuration without it
    /// does, as a fresh one does. Not exported: Jellyfin has no such setting.
    pub replace_jellyfin_logo: bool,
}

impl Default for JavaScriptInjectorConfig {
    fn default() -> Self {
        Self {
            custom_java_scripts: Vec::new(),
            plugin_java_scripts: Vec::new(),
            disable_script_injection_middleware: false,
            allow_external_script_urls: false,
            replace_jellyfin_logo: true,
        }
    }
}

/// An administrator's script (`CustomJavaScriptEntry`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct CustomJavaScriptEntry {
    /// The label the page shows and errors name.
    pub name: String,
    /// The script's code, run inline.
    pub script: String,
    /// A URL the script loads from instead of `script`.
    pub src: String,
    /// Whether it is loaded as an ES module.
    pub module: bool,
    /// Whether it runs at all.
    pub enabled: bool,
    /// Whether it runs only for a signed-in user.
    pub requires_authentication: bool,
}

impl Default for CustomJavaScriptEntry {
    fn default() -> Self {
        Self {
            name: DEFAULT_SCRIPT_NAME.to_owned(),
            script: String::new(),
            src: String::new(),
            module: false,
            enabled: true,
            requires_authentication: false,
        }
    }
}

/// A script another plugin registered (`PluginJavaScriptEntry`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct PluginJavaScriptEntry {
    /// The script itself, as an administrator's entry holds it.
    #[serde(flatten)]
    pub entry: CustomJavaScriptEntry,
    /// The id the registering plugin gave it.
    pub id: String,
    /// The registering plugin's id.
    pub plugin_id: String,
    /// The registering plugin's name.
    pub plugin_name: String,
    /// The registering plugin's version.
    pub plugin_version: String,
}

/// Keeps `value` storable in Jellyfin's XML configuration file: a port of
/// `XmlSanitizer.Sanitize`. An empty value becomes `fallback`; otherwise every
/// character XML 1.0 cannot hold is removed. A Rust string holds no unpaired
/// surrogate (a body escaping one, `"\ud800"`, is refused with a 400 before
/// the save reaches this, as the configuration save's parity row records for
/// a body that does not parse), so upstream's surrogate-pair branch is the
/// supplementary-plane arm of the match.
fn sanitize(value: &str, fallback: &str) -> String {
    if value.is_empty() {
        return fallback.to_owned();
    }
    value
        .chars()
        .filter(|c| {
            matches!(
                c,
                '\t' | '\n' | '\r'
                    | '\u{20}'..='\u{D7FF}'
                    | '\u{E000}'..='\u{FFFD}'
                    | '\u{10000}'..
            )
        })
        .collect()
}

/// The save hook, upstream's typed bind of each entry: a member the entry
/// leaves out gets its initializer, a text member is sanitized as its setter
/// does (a null is the setter's null: the fallback). A member of another kind
/// is stored as posted, as every plugin's list elements are; nothing else in
/// the document changes.
fn sanitize_saved_config(config: &mut serde_json::Map<String, serde_json::Value>) {
    for (list, extra) in [
        ("CustomJavaScripts", &[][..]),
        ("PluginJavaScripts", &PLUGIN_ENTRY_MEMBERS[..]),
    ] {
        let Some(serde_json::Value::Array(entries)) = config.get_mut(list) else {
            continue;
        };
        for entry in entries
            .iter_mut()
            .filter_map(serde_json::Value::as_object_mut)
        {
            for (name, member) in ENTRY_MEMBERS.iter().chain(extra) {
                match (member, entry.get_mut(*name)) {
                    (Member::Text(fallback), Some(serde_json::Value::String(text))) => {
                        *text = sanitize(text, fallback);
                    }
                    (Member::Text(fallback), Some(value @ serde_json::Value::Null)) => {
                        *value = serde_json::Value::String((*fallback).to_owned());
                    }
                    (Member::Text(fallback), None) => {
                        entry.insert((*name).to_owned(), (*fallback).into());
                    }
                    (Member::Flag(initial), None) => {
                        entry.insert((*name).to_owned(), (*initial).into());
                    }
                    _ => {}
                }
            }
        }
    }
}

/// The `/Plugins` surface of the JavaScript Injector extension.
#[derive(Debug, Default, Clone, Copy)]
pub struct JavaScriptInjectorExtension;

impl Extension for JavaScriptInjectorExtension {
    fn id(&self) -> Uuid {
        EXTENSION_ID
    }

    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: EXTENSION_ID,
            name: SETTINGS_PAGE_NAME.to_owned(),
            // The upstream plugin version the port (and its vendored settings
            // page) tracks.
            version: "4.2.0.0".to_owned(),
            description: "Inject custom JavaScript into the Jellyfin web UI.".to_owned(),
            // On by default, as File Transformation and Merge Versions are
            // (owner decision D4).
            enabled: true,
            has_image: false,
            can_uninstall: false,
            configuration_file_name: Some(CONFIGURATION_FILE_NAME.to_owned()),
            not_supported: false,
        }
    }

    fn default_config(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(&JavaScriptInjectorConfig::default())
            .unwrap_or_else(|_| b"{}".to_vec())
    }

    fn config_pages(&self) -> Vec<PluginConfigPage> {
        // The upstream plugin's own settings page (vendored by `build.rs`), as
        // `GetPages` declares it.
        vec![PluginConfigPage {
            name: SETTINGS_PAGE_NAME.to_owned(),
            bytes: include_bytes!(concat!(
                env!("OUT_DIR"),
                "/javascriptinjector/configPage.html"
            ))
            .to_vec(),
            enable_in_main_menu: true,
            content_type: None,
            display_name: Some("JS Injector".to_owned()),
            menu_icon: Some("code".to_owned()),
        }]
    }

    fn config_save(&self) -> Option<fn(&mut serde_json::Map<String, serde_json::Value>)> {
        Some(sanitize_saved_config)
    }

    fn tasks(&self, _cx: &ExtensionContext) -> Vec<Arc<dyn ScheduledTask>> {
        Vec::new()
    }
}

/// The settings page's stylesheet (`Configuration/configPage.css`).
const CONFIG_PAGE_CSS: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/javascriptinjector/configPage.css"
));

/// The code editor's files the controller's `VendorAssets` allowlist serves,
/// by the name a request gives (matched exactly, as the dictionary's default
/// comparer does).
const VENDOR_ASSETS: [(&str, &[u8]); 11] = [
    (
        "codemirror.min.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/codemirror.min.js"
        )),
    ),
    (
        "codemirror.min.css",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/codemirror.min.css"
        )),
    ),
    (
        "javascript.min.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/javascript.min.js"
        )),
    ),
    (
        "matchbrackets.min.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/matchbrackets.min.js"
        )),
    ),
    (
        "closebrackets.min.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/closebrackets.min.js"
        )),
    ),
    (
        "active-line.min.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/active-line.min.js"
        )),
    ),
    (
        "material-darker.min.css",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/material-darker.min.css"
        )),
    ),
    (
        "lint.min.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/javascriptinjector/lint.min.js")),
    ),
    (
        "lint.min.css",
        include_bytes!(concat!(env!("OUT_DIR"), "/javascriptinjector/lint.min.css")),
    ),
    (
        "javascript-lint.min.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/javascript-lint.min.js"
        )),
    ),
    (
        "jshint.min.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/javascriptinjector/jshint.min.js"
        )),
    ),
];

/// A settings-page asset by its path below `/JavaScriptInjector/`, as the
/// controller's `GetVendorAsset` and `GetConfigPageStylesheet` serve it.
fn page_asset(path: &str) -> Option<WebAsset> {
    if path == "Configuration/configPage.css" {
        // "Unversioned URL, so revalidate instead of caching long-term."
        return Some(WebAsset {
            bytes: CONFIG_PAGE_CSS,
            content_type: "text/css",
            cache_control: "no-cache",
        });
    }
    let name = path.strip_prefix("vendor/")?;
    let (name, bytes) = VENDOR_ASSETS.iter().find(|(file, _)| *file == name)?;
    Some(WebAsset {
        bytes,
        // Upstream's test: the name ends in ".css", ignoring case.
        content_type: if std::path::Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("css"))
        {
            "text/css"
        } else {
            "application/javascript"
        },
        cache_control: "public, max-age=31536000, immutable",
    })
}

/// The JavaScript Injector's service behind its routes. It reads the plugin's
/// enabled flag through the plugin manager on every call, so enabling or
/// disabling the plugin applies at once.
pub struct JavaScriptInjectorService {
    plugins: Arc<dyn PluginManager>,
    /// The (public, private) bundles of the saved configuration, the private
    /// one ending with the version script while its branding switch is on,
    /// from the first request until the next save. Upstream builds them on every
    /// request; `public.js` is anonymous, so they are built once.
    bundles: tokio::sync::Mutex<Option<(Arc<str>, Arc<str>)>>,
    /// The "Use Ferrofin branding" switch of the saved configuration, from
    /// the first request that reads it until the next save, for the same
    /// reason: the logo, manifest and translation files are anonymous.
    replace_logo: tokio::sync::Mutex<Option<bool>>,
    /// Held across a registration's read, change and write of the
    /// configuration, so two at once both land. A save from the settings page
    /// does not take it: one landing between a registration's read and write
    /// is lost, as an edit of a stale page is.
    registrations: tokio::sync::Mutex<()>,
}

impl JavaScriptInjectorService {
    /// A service over the plugin manager (the enabled flag, the configuration).
    #[must_use]
    pub fn new(plugins: Arc<dyn PluginManager>) -> Self {
        Self {
            plugins,
            bundles: tokio::sync::Mutex::new(None),
            replace_logo: tokio::sync::Mutex::new(None),
            registrations: tokio::sync::Mutex::new(()),
        }
    }

    /// Reads the configuration, lets `edit` change it, and saves it through
    /// the plugin manager (its save hook, then the change event that rebuilds
    /// the bundles) when `edit` says it changed something. The lock is held
    /// across that event, so its handlers must not register or unregister.
    async fn edit_configuration<T: Send>(
        &self,
        edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> (T, bool) + Send,
    ) -> Result<T, ServiceError> {
        let _one_at_a_time = self.registrations.lock().await;
        let saved = self.plugins.get_plugin_configuration(EXTENSION_ID).await?;
        let mut config = serde_json::from_slice(&saved).map_err(|err| {
            ServiceError::backend(format!("read the JavaScript Injector configuration: {err}"))
        })?;
        let (outcome, changed) = edit(&mut config);
        if changed {
            let config = serde_json::to_vec(&config).map_err(ServiceError::backend_source)?;
            self.plugins
                .set_plugin_configuration(EXTENSION_ID, config)
                .await?;
        }
        Ok(outcome)
    }

    /// Forgets the kept bundles and branding switch, so the next request reads
    /// them from the saved configuration.
    async fn configuration_saved(&self) {
        *self.bundles.lock().await = None;
        *self.replace_logo.lock().await = None;
    }

    /// Whether the saved configuration's "Use Ferrofin branding" switch is
    /// on. A configuration that cannot be read keeps Jellyfin's logo and name
    /// and is read again at the next request; one whose switch cannot be
    /// parsed keeps it until the next save, as the bundles do.
    async fn replaces_logo(&self) -> bool {
        // Held while reading, so a save's reset waits for a read before it.
        let mut kept = self.replace_logo.lock().await;
        if let Some(replace) = *kept {
            return replace;
        }
        let config = match self.plugins.get_plugin_configuration(EXTENSION_ID).await {
            Ok(config) => config,
            Err(err) => {
                tracing::debug!(
                    error = %err,
                    "JavaScript Injector configuration not read; Jellyfin's logo and name served"
                );
                return false;
            }
        };
        let replace = logo::switch(&config).unwrap_or_else(|err| {
            // Its position only: the message can quote a stored value.
            tracing::warn!(
                line = err.line(),
                column = err.column(),
                "JavaScript Injector branding switch unreadable; Jellyfin's logo and name served until the next save"
            );
            false
        });
        *kept.insert(replace)
    }

    /// Whether the web client gets Ferrofin's branding: the plugin enabled
    /// and its "Use Ferrofin branding" switch on.
    async fn brands(&self) -> bool {
        self.enabled().await && self.replaces_logo().await
    }

    /// Whether the plugin is registered and enabled. A plugin manager that
    /// cannot answer counts as disabled, so the routes answer `404`.
    async fn enabled(&self) -> bool {
        matches!(
            self.plugins.get_plugin(EXTENSION_ID).await,
            Ok(Some(plugin)) if plugin.enabled
        )
    }
}

#[async_trait]
impl JavaScriptInjectorManager for JavaScriptInjectorService {
    async fn page_asset(&self, path: &str) -> Option<WebAsset> {
        let asset = page_asset(path)?;
        self.enabled().await.then_some(asset)
    }

    async fn script_bundle(&self, requires_authentication: bool) -> Option<Arc<str>> {
        if !self.enabled().await {
            return None;
        }
        // Held while building, so a save's reset waits for a build that read
        // the configuration before it.
        let mut kept = self.bundles.lock().await;
        let pick = |(public, private): &(Arc<str>, Arc<str>)| {
            Arc::clone(if requires_authentication {
                private
            } else {
                public
            })
        };
        if let Some(bundles) = &*kept {
            return Some(pick(bundles));
        }
        // Not kept when unreadable, so a transient failure is not served on.
        let config = match self.plugins.get_plugin_configuration(EXTENSION_ID).await {
            Ok(config) => config,
            Err(err) => {
                tracing::debug!(error = %err, "JavaScript Injector configuration not read");
                return Some(Arc::from(bundle::CONFIGURATION_NOT_LOADED));
            }
        };
        let (public, mut private) = bundle::bundles(&config);
        // The same configuration's switch, so the bundle and it change together.
        if logo::switch(&config).unwrap_or(false) {
            private.push_str(&branding::version_script());
        }
        let bundles = (Arc::from(public), Arc::from(private));
        let picked = pick(&bundles);
        *kept = Some(bundles);
        Some(picked)
    }

    async fn rewrite_index(&self, html: &str) -> Option<String> {
        let enabled = self.enabled().await;
        let block =
            enabled.then(|| loader::injection_block(loader::ticks(std::time::SystemTime::now())));
        let shell = if enabled && self.replaces_logo().await {
            let named = branding::page_shell(html);
            logo::icon_links(named.as_deref().unwrap_or(html)).or(named)
        } else {
            None
        };
        loader::rewrite_index(shell.as_deref().unwrap_or(html), block.as_deref()).or(shell)
    }

    async fn logo_override(&self, web_path: &str) -> Option<WebLogo> {
        let image = logo::image(web_path)?;
        Some(if self.brands().await {
            WebLogo::Replaced(image)
        } else {
            WebLogo::Kept
        })
    }

    fn brands_web_file(&self, web_path: &str) -> bool {
        branding::brands(web_path)
    }

    async fn rebrand_web_file(&self, web_path: &str, text: &str) -> Option<String> {
        if !branding::brands(web_path) || !self.brands().await {
            return None;
        }
        branding::rebrand(web_path, text)
    }

    async fn register_script(&self, script: ScriptRegistration) -> Result<(), ServiceError> {
        registration::validate(&script).map_err(ServiceError::invalid_input)?;
        self.edit_configuration(|config| (registration::register(config, &script), true))
            .await?;
        tracing::info!(
            script_id = ?script.id,
            plugin_name = ?script.plugin_name,
            "JavaScript Injector script registered"
        );
        Ok(())
    }

    async fn unregister_script(&self, script_id: &str) -> Result<bool, ServiceError> {
        if bundle::is_blank(script_id) {
            return Ok(false);
        }
        let removed = self
            .edit_configuration(|config| {
                let removed = registration::unregister(config, script_id);
                (removed, removed)
            })
            .await?;
        if removed {
            tracing::info!(?script_id, "JavaScript Injector script unregistered");
        }
        Ok(removed)
    }

    async fn unregister_plugin_scripts(&self, plugin_id: &str) -> Result<usize, ServiceError> {
        if bundle::is_blank(plugin_id) {
            return Ok(0);
        }
        let removed = self
            .edit_configuration(|config| {
                let removed = registration::unregister_plugin(config, plugin_id);
                (removed, removed > 0)
            })
            .await?;
        if removed > 0 {
            tracing::info!(
                ?plugin_id,
                count = removed,
                "JavaScript Injector scripts unregistered"
            );
        }
        Ok(removed)
    }
}

/// Has `service` forget its bundles and branding switch on every plugin
/// configuration save (`PluginConfigurationChanged`); the save awaits it, so
/// the next request serves what it saved. Called once by the composition root.
pub fn subscribe(events: &dyn EventSubscriber, service: &Arc<JavaScriptInjectorService>) {
    let service = Arc::clone(service);
    events.subscribe(
        PLUGIN_CONFIGURATION_CHANGED,
        Arc::new(move |_payload: &str| {
            let service = Arc::clone(&service);
            Box::pin(async move {
                service.configuration_saved().await;
                Ok(())
            })
        }),
    );
}

#[cfg(test)]
mod tests;
