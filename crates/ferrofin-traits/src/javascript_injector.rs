//! The JavaScript Injector extension's seam: what its `/JavaScriptInjector/*`
//! routes ask of it.
//!
//! The extension (`ferrofin-extensions::javascript_injector`, a port of
//! `n00bcodr/Jellyfin-JavaScript-Injector`) implements it; the handlers in
//! `ferrofin-api` depend only on this trait.

use std::sync::Arc;

use async_trait::async_trait;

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
    /// `private.js`. `None` while the plugin is disabled.
    async fn script_bundle(&self, requires_authentication: bool) -> Option<Arc<str>>;

    /// The web client's `index.html` as it is to be sent: any loader block an
    /// earlier version of the plugin wrote into the file removed and, while
    /// the plugin is enabled, the loader of the two bundles inserted before
    /// the last `</body>`. `None` when the page goes out as it is.
    async fn rewrite_index(&self, html: &str) -> Option<String>;
}

fn _assert_object_safe_javascript_injector_manager(_: &dyn JavaScriptInjectorManager) {}
