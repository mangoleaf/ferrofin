//! `JavaScriptInjectorController` — the JavaScript Injector plugin's own
//! routes (n00bcodr/Jellyfin-JavaScript-Injector `4.2.0.0`).
//!
//! The settings page's assets, served from the extension's compiled-in copies:
//! - `GET /JavaScriptInjector/vendor/{fileName}` — the CodeMirror editor's
//!   files, from an allowlist (`GetVendorAsset`);
//! - `GET /JavaScriptInjector/Configuration/configPage.css` — the page's
//!   stylesheet (`GetConfigPageStylesheet`).
//!
//! Both are anonymous, as upstream's `[AllowAnonymous]`, and answer `404`
//! while the plugin is disabled or the extension is not wired: a Jellyfin
//! server registers a plugin's controller only while the plugin runs.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::javascript_injector::WebAsset;

use crate::error::ApiError;
use crate::state::AppState;

/// The asset at `path` below `/JavaScriptInjector/`, or the `404` of a name
/// off the allowlist, a disabled plugin or a server without the extension.
async fn serve(state: &AppState, path: &str) -> Result<Response, ApiError> {
    let asset = match &state.javascript_injector {
        Some(injector) => injector.page_asset(path).await,
        None => None,
    };
    let WebAsset {
        bytes,
        content_type,
        cache_control,
    } = asset.ok_or_else(|| ServiceError::not_found("no such JavaScript Injector asset"))?;
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, cache_control),
        ],
        bytes,
    )
        .into_response())
}

/// `GET /JavaScriptInjector/vendor/{fileName}` — one of the code editor's
/// files the settings page loads, so it needs no CDN.
///
/// Port of `JavaScriptInjectorController.GetVendorAsset`: the name must be one
/// of the eleven the controller lists (compared exactly); a `.css` name is
/// `text/css`, any other `application/javascript`, cached for a year.
#[utoipa::path(
    get,
    path = "/JavaScriptInjector/vendor/{fileName}",
    params(("fileName" = String, Path, description = "The editor file's name")),
    responses(
        (status = 200, description = "The file"),
        (status = 404, description = "No such file, or the plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn get_vendor_asset(
    State(state): State<AppState>,
    Path(file_name): Path<String>,
) -> Result<Response, ApiError> {
    serve(&state, &format!("vendor/{file_name}")).await
}

/// `GET /JavaScriptInjector/Configuration/configPage.css` — the settings
/// page's stylesheet, which the page links itself because jellyfin-web strips
/// the `<style>` tags of a page it loads.
///
/// Port of `JavaScriptInjectorController.GetConfigPageStylesheet`: `text/css`,
/// revalidated on every use (`no-cache`).
#[utoipa::path(
    get,
    path = "/JavaScriptInjector/Configuration/configPage.css",
    responses(
        (status = 200, description = "The stylesheet"),
        (status = 404, description = "The plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn get_config_page_stylesheet(State(state): State<AppState>) -> Result<Response, ApiError> {
    serve(&state, "Configuration/configPage.css").await
}

/// Registers this controller's routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/JavaScriptInjector/vendor/{fileName}",
            get(get_vendor_asset),
        )
        .route(
            "/JavaScriptInjector/Configuration/configPage.css",
            get(get_config_page_stylesheet),
        )
}
