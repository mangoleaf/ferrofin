//! `JavaScriptInjectorController` — the JavaScript Injector plugin's own
//! routes (n00bcodr/Jellyfin-JavaScript-Injector `4.2.0.0`).
//!
//! - `GET /JavaScriptInjector/vendor/{fileName}` — the CodeMirror editor's
//!   files, from an allowlist (`GetVendorAsset`);
//! - `GET /JavaScriptInjector/Configuration/configPage.css` — the settings
//!   page's stylesheet (`GetConfigPageStylesheet`);
//! - `GET /JavaScriptInjector/public.js` and `GET /JavaScriptInjector/private.js`
//!   — the saved scripts as the web client runs them (`GetPublicScript`,
//!   `GetPrivateScript`).
//!
//! All but `private.js` are anonymous, as upstream's `[AllowAnonymous]`; all
//! answer `404` while the plugin is disabled or the extension is not wired: a
//! Jellyfin server registers a plugin's controller only while the plugin runs.
//! `private.js` checks the caller first, as the other plugin routes here, so an
//! anonymous request is `401` even then, where upstream's unregistered route is
//! `404`.

use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ferrofin_traits::javascript_injector::WebAsset;

use crate::auth::RequireAuth;
use crate::error::{ApiError, ProblemStatus};
use crate::extract::Path;
use crate::state::AppState;

/// The refusal of a disabled plugin or a server without the extension: no
/// controller, so no route.
const NOT_AVAILABLE: ApiError = ApiError::NoRoute("JavaScript Injector is not available");

/// The settings page's stylesheet, below `/JavaScriptInjector/`.
const STYLESHEET: &str = "Configuration/configPage.css";

/// The asset at `path` below `/JavaScriptInjector/`, or the controller's
/// `NotFound()` for a name off the allowlist.
async fn serve(state: &AppState, path: &str) -> Result<Response, ApiError> {
    let injector = state.javascript_injector.as_ref().ok_or(NOT_AVAILABLE)?;
    let Some(asset) = injector.page_asset(path).await else {
        // `page_asset` has the stylesheet exactly while the plugin is enabled.
        let enabled = injector.page_asset(STYLESHEET).await.is_some();
        return Err(if enabled {
            ApiError::Problem(ProblemStatus::NotFound)
        } else {
            NOT_AVAILABLE
        });
    };
    let WebAsset {
        bytes,
        content_type,
        cache_control,
    } = asset;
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
    serve(&state, STYLESHEET).await
}

/// The public or private bundle, or the `404` of a disabled plugin or a
/// server without the extension. `ContentResult` with its content type as
/// given: `application/javascript`, no charset, no cache header.
async fn serve_bundle(
    state: &AppState,
    requires_authentication: bool,
) -> Result<Response, ApiError> {
    let bundle = match &state.javascript_injector {
        Some(injector) => injector.script_bundle(requires_authentication).await,
        None => None,
    };
    let bundle = bundle.ok_or(NOT_AVAILABLE)?;
    Ok((
        [(header::CONTENT_TYPE, "application/javascript")],
        bundle.to_string(),
    )
        .into_response())
}

/// `GET /JavaScriptInjector/public.js` — the enabled scripts that need no
/// signed-in user, as one script.
///
/// Port of `JavaScriptInjectorController.GetPublicScript` (`GenerateScript`
/// over the scripts without `RequiresAuthentication`). Its `v` query value is
/// a cache-buster, accepted and ignored.
#[utoipa::path(
    get,
    path = "/JavaScriptInjector/public.js",
    params(("v" = Option<String>, Query, description = "Ignored; a cache-buster")),
    responses(
        (status = 200, description = "The public scripts bundle"),
        (status = 404, description = "The plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn get_public_script(State(state): State<AppState>) -> Result<Response, ApiError> {
    serve_bundle(&state, false).await
}

/// `GET /JavaScriptInjector/private.js` — the enabled scripts that need a
/// signed-in user, and Ferrofin's version script while its branding is on,
/// for any signed-in user (`[Authorize]`).
///
/// Port of `JavaScriptInjectorController.GetPrivateScript`.
#[utoipa::path(
    get,
    path = "/JavaScriptInjector/private.js",
    params(("v" = Option<String>, Query, description = "Ignored; a cache-buster")),
    responses(
        (status = 200, description = "The private scripts bundle"),
        (status = 401, description = "Not signed in"),
        (status = 404, description = "The plugin is disabled or not available")
    ),
    tag = "ferrofin"
)]
async fn get_private_script(
    _auth: RequireAuth,
    State(state): State<AppState>,
) -> Result<Response, ApiError> {
    serve_bundle(&state, true).await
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
        .route("/JavaScriptInjector/public.js", get(get_public_script))
        .route("/JavaScriptInjector/private.js", get(get_private_script))
}
