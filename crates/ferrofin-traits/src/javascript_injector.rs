//! The JavaScript Injector extension's seam: what its `/JavaScriptInjector/*`
//! routes ask of it.
//!
//! The extension (`ferrofin-extensions::javascript_injector`, a port of
//! `n00bcodr/Jellyfin-JavaScript-Injector`) implements it; the handlers in
//! `ferrofin-api` and the other compiled-in extensions depend only on this
//! trait.

use std::sync::Arc;

use async_trait::async_trait;

use crate::error::ServiceError;

/// A file the extension serves as it is: its bytes and the headers that go with
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebAsset {
    /// The file's contents, compiled into the server.
    pub bytes: &'static [u8],
    /// The `Content-Type` it is served with.
    pub content_type: &'static str,
    /// The `Cache-Control` it is served with.
    pub cache_control: &'static str,
}

/// The answer for a `/web` file that holds one of Jellyfin's square logos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebLogo {
    /// Ferrofin's image goes out in the file's place.
    Replaced(WebAsset),
    /// The file on disk goes out: the plugin is disabled or its "Replace
    /// Jellyfin logo" switch is off.
    Kept,
}

/// A script a compiled-in extension hands to the JavaScript Injector
/// (upstream's `JavaScriptRegistrationPayload`). It is listed under "Plugin
/// Scripts" on the plugin's settings page and served in the bundle
/// `requires_authentication` selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRegistration {
    /// The script's id, unique across extensions; registering it again
    /// updates the entry. At most 100 UTF-16 code units.
    pub id: String,
    /// The label the settings page shows. At most 200 UTF-16 code units.
    pub name: String,
    /// The script's code, run inline. At most 524,288 UTF-16 code units.
    pub script: String,
    /// A URL the script loads from instead of `script`: an `http(s)` URL or a
    /// root-relative path. An `http(s)` URL is accepted but served only while
    /// the administrator allows external script URLs on the settings page.
    pub src: Option<String>,
    /// Whether it is loaded as an ES module.
    pub module: bool,
    /// Whether it runs at all. An administrator can switch it off on the
    /// settings page, but registering the id again sets it to this value, as
    /// upstream's `UpdateScriptEntry` does: an extension that registers at
    /// every start turns a switched-off script back on.
    pub enabled: bool,
    /// Whether it runs only for a signed-in user (`private.js`).
    pub requires_authentication: bool,
    /// The registering extension's id.
    pub plugin_id: String,
    /// The registering extension's name.
    pub plugin_name: String,
    /// The registering extension's version.
    pub plugin_version: Option<String>,
}

impl Default for ScriptRegistration {
    /// Upstream's initializers: enabled, everything else empty or off.
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            script: String::new(),
            src: None,
            module: false,
            enabled: true,
            requires_authentication: false,
            plugin_id: String::new(),
            plugin_name: String::new(),
            plugin_version: None,
        }
    }
}

/// The JavaScript Injector plugin's service behind its routes.
#[async_trait]
pub trait JavaScriptInjectorManager: Send + Sync {
    /// A settings-page asset by its path below `/JavaScriptInjector/`:
    /// `vendor/<file name>` (the code editor's files) or
    /// `Configuration/configPage.css`. `None` for any other path, and while the
    /// plugin is disabled, so the route answers `404` as a Jellyfin server whose
    /// disabled plugin registers no controller.
    async fn page_asset(&self, path: &str) -> Option<WebAsset>;

    /// The scripts bundle: `public.js` (the enabled scripts that do not
    /// require authentication) or, with `requires_authentication`,
    /// `private.js`, which ends with the script showing Ferrofin's version
    /// while "Use Ferrofin branding" is on. `None` while the plugin is
    /// disabled.
    async fn script_bundle(&self, requires_authentication: bool) -> Option<Arc<str>>;

    /// The web client's `index.html` as it is to be sent: any loader block an
    /// earlier version of the plugin wrote into the file removed and, while
    /// the plugin is enabled, the loader of the two bundles inserted before
    /// the last `</body>` and, while its "Use Ferrofin branding" switch is on
    /// too, Ferrofin's name in the page's title and application name and the
    /// links to the square logo files given a `?ferrofin=<hash>` query. `None`
    /// when the page goes out as it is.
    async fn rewrite_index(&self, html: &str) -> Option<String>;

    /// For a file jellyfin-web keeps one of Jellyfin's square logos in, by its
    /// path below `/web/`: whether Ferrofin's image replaces it. `None` for any
    /// other file, which the extension leaves alone.
    async fn logo_override(&self, web_path: &str) -> Option<WebLogo>;

    /// Whether a `/web` file, by its path below `/web/`, is one jellyfin-web
    /// names this server "Jellyfin" in, which
    /// [`rebrand_web_file`](Self::rebrand_web_file) may rewrite:
    /// `manifest.json` and the per-language translation files. By name alone,
    /// without I/O.
    fn brands_web_file(&self, web_path: &str) -> bool;

    /// A file [`brands_web_file`](Self::brands_web_file) names, as it is to be
    /// sent: Ferrofin's name where Jellyfin's names this server. `None` when
    /// it goes out as it is: the plugin disabled, its "Use Ferrofin branding"
    /// switch off, or nothing to rename.
    async fn rebrand_web_file(&self, web_path: &str, text: &str) -> Option<String>;

    /// Adds a script under "Plugin Scripts", or replaces every member of the
    /// one with the same id (its `Enabled` included), and saves the
    /// configuration. A registration upstream's `ValidatePayload` refuses is
    /// [`ServiceError::InvalidInput`] with its message; a failure to read or
    /// write the configuration is returned as the plugin manager gave it.
    /// Saved whether or not the plugin is enabled. Not to be called from a
    /// `PluginConfigurationChanged` handler: the save announces that event
    /// while the registrations' lock is held.
    async fn register_script(&self, script: ScriptRegistration) -> Result<(), ServiceError>;

    /// Removes the plugin script with this id; whether one was removed. A
    /// blank id removes nothing.
    async fn unregister_script(&self, script_id: &str) -> Result<bool, ServiceError>;

    /// Removes every script the extension with this id registered; how many.
    /// A blank id removes nothing.
    async fn unregister_plugin_scripts(&self, plugin_id: &str) -> Result<usize, ServiceError>;
}

fn _assert_object_safe_javascript_injector_manager(_: &dyn JavaScriptInjectorManager) {}
