//! Handler tests for the JavaScript Injector plugin's own routes
//! (`handlers::javascript_injector`, upstream
//! `JavaScriptInjectorController`).
//!
//! Each test drives a route through the real router against a
//! [`FakeInjector`], asserting the status, the headers, the body and what the
//! manager was asked. Every route but `private.js` is anonymous, so the caller
//! is nobody unless a test signs in.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{authed_fake_state, fake_state};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::javascript_injector::{
    JavaScriptInjectorManager, ScriptRegistration, WebAsset, WebLogo,
};
use tower::ServiceExt;

/// A [`JavaScriptInjectorManager`] fake: enabled or not, serving one editor
/// file, the stylesheet and a bundle naming which it is, and keeping what it
/// was asked for.
struct FakeInjector {
    enabled: bool,
    asked: Mutex<Vec<String>>,
}

impl FakeInjector {
    fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            asked: Mutex::new(Vec::new()),
        })
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().expect("asked").clone()
    }
}

#[async_trait]
impl JavaScriptInjectorManager for FakeInjector {
    async fn page_asset(&self, path: &str) -> Option<WebAsset> {
        self.asked.lock().expect("asked").push(path.to_owned());
        if !self.enabled {
            return None;
        }
        match path {
            "vendor/codemirror.min.js" => Some(WebAsset {
                bytes: b"/* codemirror */",
                content_type: "application/javascript",
                cache_control: "public, max-age=31536000, immutable",
            }),
            "Configuration/configPage.css" => Some(WebAsset {
                bytes: b".jsi{}",
                content_type: "text/css",
                cache_control: "no-cache",
            }),
            _ => None,
        }
    }

    async fn script_bundle(&self, requires_authentication: bool) -> Option<Arc<str>> {
        let which = if requires_authentication {
            "private"
        } else {
            "public"
        };
        self.asked
            .lock()
            .expect("asked")
            .push(format!("{which}.js"));
        self.enabled
            .then(|| Arc::from(format!("/* {which} bundle */")))
    }

    async fn rewrite_index(&self, _html: &str) -> Option<String> {
        None
    }

    async fn logo_override(&self, _web_path: &str) -> Option<WebLogo> {
        None
    }

    fn brands_web_file(&self, _web_path: &str) -> bool {
        false
    }

    async fn rebrand_web_file(&self, _web_path: &str, _text: &str) -> Option<String> {
        None
    }

    async fn register_script(&self, _script: ScriptRegistration) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn unregister_script(&self, _script_id: &str) -> Result<bool, ServiceError> {
        Ok(false)
    }

    async fn unregister_plugin_scripts(&self, _plugin_id: &str) -> Result<usize, ServiceError> {
        Ok(0)
    }
}

async fn get(state: AppState, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body")
        .to_vec();
    (status, headers, body)
}

#[tokio::test]
async fn an_editor_file_is_served_anonymously_with_its_type_and_a_years_cache() {
    let fake = FakeInjector::new(true);
    let (status, headers, body) = get(
        fake_state().with_javascript_injector(fake.clone()),
        "/JavaScriptInjector/vendor/codemirror.min.js",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"/* codemirror */");
    assert_eq!(headers[header::CONTENT_TYPE], "application/javascript");
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(fake.asked(), ["vendor/codemirror.min.js"]);
}

#[tokio::test]
async fn the_stylesheet_is_served_anonymously_for_revalidation() {
    let fake = FakeInjector::new(true);
    let (status, headers, body) = get(
        fake_state().with_javascript_injector(fake.clone()),
        "/JavaScriptInjector/Configuration/configPage.css",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b".jsi{}");
    assert_eq!(headers[header::CONTENT_TYPE], "text/css");
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(fake.asked(), ["Configuration/configPage.css"]);
}

#[tokio::test]
async fn a_name_off_the_allowlist_is_404() {
    let fake = FakeInjector::new(true);
    let (status, _, body) = get(
        fake_state().with_javascript_injector(fake.clone()),
        "/JavaScriptInjector/vendor/other.js",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let problem: serde_json::Value = serde_json::from_slice(&body).expect("a problem document");
    assert_eq!(problem["title"], "Not Found", "the controller's NotFound()");
    assert_eq!(fake.asked()[0], "vendor/other.js");
}

/// The allowlist is a dictionary with the default comparer, so a file name
/// in another case is not on it. (The route's own segments are matched
/// ignoring case before routing: `routes::canonicalize_path`.)
#[tokio::test]
async fn the_file_name_is_compared_exactly() {
    let fake = FakeInjector::new(true);
    let (status, _, _) = get(
        fake_state().with_javascript_injector(fake.clone()),
        "/JavaScriptInjector/vendor/CodeMirror.min.js",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(fake.asked()[0], "vendor/CodeMirror.min.js");
}

#[tokio::test]
async fn a_disabled_plugin_answers_404() {
    let fake = FakeInjector::new(false);
    for uri in [
        "/JavaScriptInjector/vendor/codemirror.min.js",
        "/JavaScriptInjector/Configuration/configPage.css",
    ] {
        let (status, _, body) = get(fake_state().with_javascript_injector(fake.clone()), uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert!(body.is_empty(), "{uri}: no route");
    }
}

#[tokio::test]
async fn a_server_without_the_extension_answers_404() {
    for uri in [
        "/JavaScriptInjector/vendor/codemirror.min.js",
        "/JavaScriptInjector/Configuration/configPage.css",
    ] {
        let (status, _, body) = get(fake_state(), uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert!(body.is_empty(), "{uri}: no route");
    }
}

#[tokio::test]
async fn the_public_bundle_is_served_anonymously_as_javascript() {
    let fake = FakeInjector::new(true);
    let (status, headers, body) = get(
        fake_state().with_javascript_injector(fake.clone()),
        "/JavaScriptInjector/public.js?v=1734300000",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"/* public bundle */");
    assert_eq!(headers[header::CONTENT_TYPE], "application/javascript");
    assert!(
        headers.get(header::CACHE_CONTROL).is_none(),
        "upstream's ContentResult sets none"
    );
    assert_eq!(fake.asked(), ["public.js"]);
}

#[tokio::test]
async fn the_private_bundle_needs_a_signed_in_user() {
    let fake = FakeInjector::new(true);
    let (status, _, _) = get(
        fake_state().with_javascript_injector(fake.clone()),
        "/JavaScriptInjector/private.js",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        fake.asked().is_empty(),
        "refused before the bundle is built"
    );

    let (status, headers, body) = get(
        authed_fake_state().with_javascript_injector(fake.clone()),
        "/JavaScriptInjector/private.js?v=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"/* private bundle */");
    assert_eq!(headers[header::CONTENT_TYPE], "application/javascript");
    assert_eq!(fake.asked(), ["private.js"]);
}

#[tokio::test]
async fn the_bundles_answer_404_while_the_plugin_is_disabled_or_absent() {
    let fake = FakeInjector::new(false);
    for uri in [
        "/JavaScriptInjector/public.js",
        "/JavaScriptInjector/private.js",
    ] {
        let (status, _, _) = get(
            authed_fake_state().with_javascript_injector(fake.clone()),
            uri,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        let (status, _, _) = get(authed_fake_state(), uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri} without the extension");
    }
    // The caller is checked first, as for the other plugin routes: upstream's
    // unregistered route would be 404 here.
    let (status, _, _) = get(
        fake_state().with_javascript_injector(fake.clone()),
        "/JavaScriptInjector/private.js",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
