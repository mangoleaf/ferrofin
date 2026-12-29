// SPDX-License-Identifier: AGPL-3.0-only
//
// Tests of the port of jellyfin-smartlists-plugin's `SmartListController` routes and its
// `SmartListsProblemDetailsAttribute` (v12.3.1.0), Copyright (c) jyourstone and the SmartLists
// contributors, licensed under the GNU Affero General Public License version 3
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Handler tests for the SmartLists plugin's admin routes
//! (`handlers::smart_lists`, upstream `SmartListController`).
//!
//! Each test drives a `/Plugins/SmartLists` route through the real router
//! against a [`FakeLists`] service, asserting the status, the body (after the
//! problem-details filter) and what reached the service. The caller is an API
//! key (an administrator), a plain user, or nobody.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_api::create_router;
use ferrofin_api::handlers::PLUGIN_ROUTES;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    authed_state_with_plugins, fake_state, user_authed_state_with_plugins,
};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::DisabledPluginManager;
use ferrofin_traits::smart_lists_api::{
    SmartListsApi, SmartListsBody, SmartListsProblem, SmartListsReply,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const LIST_ID: &str = "8f6a5f52-6b0e-4d5e-9f3a-2f7f2c1e9a10";

/// A [`SmartListsApi`] fake: enabled or not, answering one fixed reply and
/// recording each call it gets past its enabled check.
struct FakeLists {
    enabled: bool,
    reply: SmartListsReply,
    calls: Mutex<Vec<String>>,
}

impl FakeLists {
    fn new(enabled: bool) -> Arc<Self> {
        Self::answering(enabled, SmartListsReply::ok(json!([])))
    }

    fn answering(enabled: bool, reply: SmartListsReply) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            reply,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    async fn answer(&self, call: String) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        self.calls.lock().expect("calls").push(call);
        Ok(self.reply.clone())
    }
}

#[async_trait::async_trait]
impl SmartListsApi for FakeLists {
    async fn ensure_enabled(&self) -> Result<(), ServiceError> {
        if self.enabled {
            Ok(())
        } else {
            Err(ServiceError::not_found("the SmartLists plugin is disabled"))
        }
    }

    async fn get_lists(&self, list_type: Option<String>) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("get_lists {list_type:?}")).await
    }

    async fn get_list(&self, id: &str) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("get_list {id}")).await
    }

    async fn create_list(
        &self,
        body: Option<Value>,
        skip_refresh: bool,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("create_list {body:?} {skip_refresh} {caller:?}"))
            .await
    }

    async fn update_list(
        &self,
        id: &str,
        body: Value,
        skip_refresh: bool,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("update_list {id} {body} {skip_refresh} {caller:?}"))
            .await
    }

    async fn delete_list(
        &self,
        id: &str,
        delete_jellyfin_list: bool,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("delete_list {id} {delete_jellyfin_list}"))
            .await
    }

    async fn fields(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("fields".to_owned()).await
    }

    async fn users(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("users".to_owned()).await
    }

    async fn current_user(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("current_user {caller:?}")).await
    }

    async fn libraries(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("libraries".to_owned()).await
    }

    async fn enable_list(&self, id: &str) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("enable_list {id}")).await
    }

    async fn disable_list(&self, id: &str) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("disable_list {id}")).await
    }

    async fn refresh_list(&self, id: &str) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("refresh_list {id}")).await
    }

    async fn refresh_all(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("refresh_all".to_owned()).await
    }

    async fn refresh_direct(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("refresh_direct".to_owned()).await
    }

    async fn refresh_status(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("refresh_status".to_owned()).await
    }

    async fn refresh_history(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("refresh_history".to_owned()).await
    }

    async fn ongoing_operations(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("ongoing_operations".to_owned()).await
    }

    async fn timer_status(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("timer_status".to_owned()).await
    }

    async fn restart_timer(&self) -> Result<SmartListsReply, ServiceError> {
        self.answer("restart_timer".to_owned()).await
    }

    async fn user_page(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_page {}", caller.is_some())).await
    }

    async fn user_lists(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_lists {}", caller.is_some()))
            .await
    }

    async fn user_get_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_get_list {} {id}", caller.is_some()))
            .await
    }

    async fn user_create_list(
        &self,
        caller: Option<Uuid>,
        body: Option<Value>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_create_list {} {body:?}", caller.is_some()))
            .await
    }

    async fn user_create_playlist(
        &self,
        caller: Option<Uuid>,
        body: Value,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_create_playlist {} {body}", caller.is_some()))
            .await
    }

    async fn user_fields(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_fields {}", caller.is_some()))
            .await
    }

    async fn user_capabilities(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_capabilities {}", caller.is_some()))
            .await
    }

    async fn user_refresh_all(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_refresh_all {}", caller.is_some()))
            .await
    }

    async fn user_enable_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_enable_list {} {id}", caller.is_some()))
            .await
    }

    async fn user_disable_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_disable_list {} {id}", caller.is_some()))
            .await
    }

    async fn user_update_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
        body: Value,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_update_list {} {id} {body}", caller.is_some()))
            .await
    }

    async fn user_delete_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
        delete_jellyfin_list: bool,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!(
            "user_delete_list {} {id} {delete_jellyfin_list}",
            caller.is_some()
        ))
        .await
    }

    async fn user_refresh_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.answer(format!("user_refresh_list {} {id}", caller.is_some()))
            .await
    }
}

fn as_admin(fake: Arc<FakeLists>) -> AppState {
    authed_state_with_plugins(Arc::new(DisabledPluginManager)).with_smart_lists(fake)
}

fn request(method: &str, path: &str, body: Option<&str>) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header("Authorization", "Token abc");
    match body {
        Some(body) => builder
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_owned())),
        None => builder.body(Body::empty()),
    }
    .expect("request")
}

struct Answer {
    status: StatusCode,
    content_type: Option<String>,
    location: Option<String>,
    body: Value,
}

async fn send(state: AppState, request: Request<Body>) -> Answer {
    let response = create_router(state)
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let header_text = |name| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let content_type = header_text(header::CONTENT_TYPE);
    let location = header_text(header::LOCATION);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    Answer {
        status,
        content_type,
        location,
        body,
    }
}

/// Every route with a request the admin page sends it.
fn page_requests() -> Vec<(&'static str, String, Option<&'static str>)> {
    let list = Some(r#"{"Type":"Playlist","Name":"Mine"}"#);
    vec![
        ("GET", "/Plugins/SmartLists".to_owned(), None),
        ("GET", format!("/Plugins/SmartLists/{LIST_ID}"), None),
        ("POST", "/Plugins/SmartLists".to_owned(), list),
        ("PUT", format!("/Plugins/SmartLists/{LIST_ID}"), list),
        ("DELETE", format!("/Plugins/SmartLists/{LIST_ID}"), None),
        ("GET", "/Plugins/SmartLists/fields".to_owned(), None),
        ("GET", "/Plugins/SmartLists/users".to_owned(), None),
        ("GET", "/Plugins/SmartLists/currentuser".to_owned(), None),
        ("GET", "/Plugins/SmartLists/libraries".to_owned(), None),
        (
            "POST",
            format!("/Plugins/SmartLists/{LIST_ID}/enable"),
            None,
        ),
        (
            "POST",
            format!("/Plugins/SmartLists/{LIST_ID}/disable"),
            None,
        ),
        (
            "POST",
            format!("/Plugins/SmartLists/{LIST_ID}/refresh"),
            None,
        ),
        ("POST", "/Plugins/SmartLists/refresh".to_owned(), None),
        (
            "POST",
            "/Plugins/SmartLists/refresh-direct".to_owned(),
            None,
        ),
        ("GET", "/Plugins/SmartLists/Status".to_owned(), None),
        ("GET", "/Plugins/SmartLists/Status/History".to_owned(), None),
        ("GET", "/Plugins/SmartLists/Status/Ongoing".to_owned(), None),
        ("GET", "/Plugins/SmartLists/Timer/Status".to_owned(), None),
        ("POST", "/Plugins/SmartLists/Timer/Restart".to_owned(), None),
    ]
}

#[tokio::test]
async fn an_admin_reaches_every_route_with_its_arguments() {
    let fake = FakeLists::new(true);
    for (method, path, body) in page_requests() {
        let answer = send(as_admin(fake.clone()), request(method, &path, body)).await;
        assert_eq!(answer.status, StatusCode::OK, "{method} {path}");
        assert_eq!(answer.body, json!([]), "{method} {path}");
    }
    let list = json!({ "Type": "Playlist", "Name": "Mine" });
    assert_eq!(
        fake.calls(),
        vec![
            "get_lists None".to_owned(),
            format!("get_list {LIST_ID}"),
            format!("create_list Some({list:?}) false None"),
            format!("update_list {LIST_ID} {list} false None"),
            format!("delete_list {LIST_ID} true"),
            "fields".to_owned(),
            "users".to_owned(),
            "current_user None".to_owned(),
            "libraries".to_owned(),
            format!("enable_list {LIST_ID}"),
            format!("disable_list {LIST_ID}"),
            format!("refresh_list {LIST_ID}"),
            "refresh_all".to_owned(),
            "refresh_direct".to_owned(),
            "refresh_status".to_owned(),
            "refresh_history".to_owned(),
            "ongoing_operations".to_owned(),
            "timer_status".to_owned(),
            "restart_timer".to_owned(),
        ]
    );
}

#[tokio::test]
async fn the_query_parameters_bind_ignoring_case() {
    let fake = FakeLists::new(true);
    let list = r#"{"Type":"Playlist","Name":"Mine"}"#;
    for (method, path, body) in [
        (
            "GET",
            "/Plugins/SmartLists?Type=collection".to_owned(),
            None,
        ),
        (
            "POST",
            "/Plugins/SmartLists?skipRefresh=true".to_owned(),
            Some(list),
        ),
        (
            "PUT",
            format!("/Plugins/SmartLists/{LIST_ID}?SKIPREFRESH=true"),
            Some(list),
        ),
        (
            "DELETE",
            format!("/Plugins/SmartLists/{LIST_ID}?deleteJellyfinList=false"),
            None,
        ),
    ] {
        let answer = send(as_admin(fake.clone()), request(method, &path, body)).await;
        assert_eq!(answer.status, StatusCode::OK, "{method} {path}");
    }
    let calls = fake.calls();
    assert_eq!(calls[0], r#"get_lists Some("collection")"#);
    assert!(calls[1].ends_with(" true None"), "{}", calls[1]);
    assert!(calls[2].ends_with(" true None"), "{}", calls[2]);
    assert_eq!(calls[3], format!("delete_list {LIST_ID} false"));
}

#[tokio::test]
async fn the_paths_match_ignoring_case() {
    // The server re-cases a path to its route before routing
    // (`canonicalize_path_case`, in ferrofin-server); the router then gets the
    // registered spelling.
    let canonical = ferrofin_api::routes::canonicalize_path("/plugins/smartlists/Fields");
    assert_eq!(canonical.as_deref(), Some("/Plugins/SmartLists/fields"));
    let fake = FakeLists::new(true);
    let answer = send(
        as_admin(fake.clone()),
        request("GET", "/Plugins/SmartLists/fields", None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(fake.calls(), vec!["fields"]);
}

#[tokio::test]
async fn a_create_without_a_body_reaches_the_service_as_none() {
    let fake = FakeLists::new(true);
    let answer = send(
        as_admin(fake.clone()),
        request("POST", "/Plugins/SmartLists", None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(fake.calls(), vec!["create_list None false None"]);
}

#[tokio::test]
async fn an_update_without_a_body_is_a_validation_problem() {
    // An empty JSON body: ASP.NET's `[FromBody, Required]` files a validation
    // problem. (Without a `Content-Type` it answers `415`, as every JSON body
    // here does.)
    let fake = FakeLists::new(true);
    let answer = send(
        as_admin(fake.clone()),
        request("PUT", &format!("/Plugins/SmartLists/{LIST_ID}"), Some("")),
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer.body["title"],
        "One or more validation errors occurred."
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn a_body_that_is_not_json_is_a_validation_problem() {
    let fake = FakeLists::new(true);
    let answer = send(
        as_admin(fake.clone()),
        request("POST", "/Plugins/SmartLists", Some("{not json")),
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert!(answer.body["errors"].is_object(), "{}", answer.body);
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn a_bare_string_error_becomes_a_factory_problem() {
    let fake = FakeLists::answering(true, SmartListsReply::text(400, "Invalid list ID format"));
    let answer = send(
        as_admin(fake),
        request("GET", "/Plugins/SmartLists/not-a-guid", None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer.content_type.as_deref(),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        answer.body["type"],
        "https://tools.ietf.org/html/rfc9110#section-15.5.1"
    );
    assert_eq!(answer.body["title"], "Bad Request");
    assert_eq!(answer.body["status"], 400);
    assert_eq!(answer.body["detail"], "Invalid list ID format");
    assert!(answer.body["traceId"].is_string(), "{}", answer.body);
}

#[tokio::test]
async fn a_message_error_becomes_a_factory_problem_with_the_same_status() {
    let fake = FakeLists::answering(
        true,
        SmartListsReply::json(500, json!({ "message": "Failed", "error": "trace" })),
    );
    let answer = send(
        as_admin(fake),
        request(
            "POST",
            &format!("/Plugins/SmartLists/{LIST_ID}/enable"),
            None,
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer.body["detail"], "Failed");
    assert_eq!(
        answer.body["title"],
        "An error occurred while processing your request."
    );
    assert!(answer.body.get("error").is_none());
}

#[tokio::test]
async fn an_actions_own_problem_keeps_its_title_and_carries_no_trace() {
    let fake = FakeLists::answering(
        true,
        SmartListsReply::problem(
            400,
            SmartListsProblem::new("Validation Error", "List data is required"),
        ),
    );
    let answer = send(as_admin(fake), request("POST", "/Plugins/SmartLists", None)).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer.body,
        json!({
            "type": "https://tools.ietf.org/html/rfc9110#section-15.5.1",
            "title": "Validation Error",
            "status": 400,
            "detail": "List data is required"
        })
    );
}

#[tokio::test]
async fn a_bare_not_found_is_a_problem_without_detail() {
    let fake = FakeLists::answering(true, SmartListsReply::not_found());
    let answer = send(
        as_admin(fake),
        request("GET", &format!("/Plugins/SmartLists/{LIST_ID}"), None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.body["title"], "Not Found");
    assert!(answer.body.get("detail").is_none());
    assert!(answer.body["traceId"].is_string());
}

#[tokio::test]
async fn a_model_state_problem_is_written_as_aspnet_writes_one() {
    let fake = FakeLists::answering(
        true,
        SmartListsReply {
            status: 400,
            body: SmartListsBody::Validation(vec![
                ("$".to_owned(), "Missing Type".to_owned()),
                ("list".to_owned(), "The list field is required.".to_owned()),
            ]),
            location: None,
        },
    );
    let answer = send(
        as_admin(fake),
        request(
            "PUT",
            &format!("/Plugins/SmartLists/{LIST_ID}"),
            Some(r#"{"Name":"x"}"#),
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer.body["errors"],
        json!({ "$": ["Missing Type"], "list": ["The list field is required."] })
    );
}

#[tokio::test]
async fn a_created_list_carries_its_location() {
    let fake = FakeLists::answering(
        true,
        SmartListsReply {
            status: 201,
            body: SmartListsBody::Json(json!({ "Id": LIST_ID, "Name": "Mine" })),
            location: Some(format!("/Plugins/SmartLists/{LIST_ID}")),
        },
    );
    let answer = send(
        as_admin(fake),
        request(
            "POST",
            "/Plugins/SmartLists",
            Some(r#"{"Type":"Playlist","Name":"Mine"}"#),
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(
        answer.location,
        Some(format!("/Plugins/SmartLists/{LIST_ID}"))
    );
    assert_eq!(answer.body["Name"], "Mine");
}

#[tokio::test]
async fn a_delete_answers_no_content() {
    let fake = FakeLists::answering(true, SmartListsReply::no_content());
    let answer = send(
        as_admin(fake),
        request("DELETE", &format!("/Plugins/SmartLists/{LIST_ID}"), None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(answer.body, Value::Null);
}

#[tokio::test]
async fn a_plain_user_is_refused_before_the_plugin_is_reached() {
    for (method, path, body) in page_requests() {
        let fake = FakeLists::new(true);
        let state = user_authed_state_with_plugins(Arc::new(DisabledPluginManager))
            .with_smart_lists(fake.clone());
        let answer = send(state, request(method, &path, body)).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(fake.calls(), Vec::<String>::new(), "{method} {path}");
    }
}

#[tokio::test]
async fn an_anonymous_caller_is_unauthorized() {
    let fake = FakeLists::new(true);
    let anonymous = Request::builder()
        .method("GET")
        .uri("/Plugins/SmartLists")
        .body(Body::empty())
        .expect("request");
    let answer = send(fake_state().with_smart_lists(fake.clone()), anonymous).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn a_disabled_plugin_answers_not_found_whatever_the_request() {
    let mut requests = page_requests();
    requests.extend([
        ("POST", "/Plugins/SmartLists".to_owned(), Some("not json")),
        (
            "PUT",
            format!("/Plugins/SmartLists/{LIST_ID}?skipRefresh=maybe"),
            Some("[]"),
        ),
        ("GET", "/Plugins/SmartLists/%20".to_owned(), None),
    ]);
    for (method, path, body) in requests {
        let fake = FakeLists::new(false);
        let answer = send(as_admin(fake.clone()), request(method, &path, body)).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(fake.calls(), Vec::<String>::new(), "{method} {path}");
    }
}

#[tokio::test]
async fn an_unwired_extension_answers_not_found() {
    for (method, path, body) in page_requests() {
        let state = authed_state_with_plugins(Arc::new(DisabledPluginManager));
        let answer = send(state, request(method, &path, body)).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
    }
}

#[test]
fn every_route_is_a_plugin_route() {
    let ours: Vec<(&str, &str)> = PLUGIN_ROUTES
        .iter()
        .filter(|(_, _, extension)| *extension == "smart-lists")
        .map(|(method, path, _)| (*method, *path))
        .collect();
    assert_eq!(
        ours,
        vec![
            ("get", "/Plugins/SmartLists"),
            ("post", "/Plugins/SmartLists"),
            ("get", "/Plugins/SmartLists/{id}"),
            ("put", "/Plugins/SmartLists/{id}"),
            ("delete", "/Plugins/SmartLists/{id}"),
            ("get", "/Plugins/SmartLists/fields"),
            ("get", "/Plugins/SmartLists/users"),
            ("get", "/Plugins/SmartLists/currentuser"),
            ("get", "/Plugins/SmartLists/libraries"),
            ("post", "/Plugins/SmartLists/{id}/enable"),
            ("post", "/Plugins/SmartLists/{id}/disable"),
            ("post", "/Plugins/SmartLists/{id}/refresh"),
            ("post", "/Plugins/SmartLists/refresh"),
            ("post", "/Plugins/SmartLists/refresh-direct"),
            ("get", "/Plugins/SmartLists/Status"),
            ("get", "/Plugins/SmartLists/Status/History"),
            ("get", "/Plugins/SmartLists/Status/Ongoing"),
            ("get", "/Plugins/SmartLists/Timer/Status"),
            ("post", "/Plugins/SmartLists/Timer/Restart"),
            ("get", "/Plugins/SmartLists/Pages/UserPlaylists"),
            ("get", "/Plugins/SmartLists/User"),
            ("post", "/Plugins/SmartLists/User"),
            ("get", "/Plugins/SmartLists/User/Playlists"),
            ("post", "/Plugins/SmartLists/User/Playlists"),
            ("get", "/Plugins/SmartLists/User/Fields"),
            ("get", "/Plugins/SmartLists/User/Capabilities"),
            ("post", "/Plugins/SmartLists/User/refresh-direct"),
            ("get", "/Plugins/SmartLists/User/{id}"),
            ("put", "/Plugins/SmartLists/User/{id}"),
            ("delete", "/Plugins/SmartLists/User/{id}"),
            ("post", "/Plugins/SmartLists/User/{id}/enable"),
            ("post", "/Plugins/SmartLists/User/{id}/disable"),
            ("post", "/Plugins/SmartLists/User/{id}/refresh"),
        ]
    );
}

// ---- The user page (`UserPagesController`, `UserSmartListController`) ----

fn as_user(fake: Arc<FakeLists>) -> AppState {
    user_authed_state_with_plugins(Arc::new(DisabledPluginManager)).with_smart_lists(fake)
}

/// Every user route with a request the user page sends it.
fn user_requests() -> Vec<(&'static str, String, Option<&'static str>)> {
    let list = Some(r#"{"Type":"Playlist","Name":"Mine"}"#);
    vec![
        (
            "GET",
            "/Plugins/SmartLists/Pages/UserPlaylists".to_owned(),
            None,
        ),
        ("GET", "/Plugins/SmartLists/User".to_owned(), None),
        ("POST", "/Plugins/SmartLists/User".to_owned(), list),
        ("GET", "/Plugins/SmartLists/User/Playlists".to_owned(), None),
        (
            "POST",
            "/Plugins/SmartLists/User/Playlists".to_owned(),
            Some(r#"{"Name":"Mine","MediaTypes":["Movie"]}"#),
        ),
        ("GET", "/Plugins/SmartLists/User/Fields".to_owned(), None),
        (
            "GET",
            "/Plugins/SmartLists/User/Capabilities".to_owned(),
            None,
        ),
        (
            "POST",
            "/Plugins/SmartLists/User/refresh-direct".to_owned(),
            None,
        ),
        ("GET", format!("/Plugins/SmartLists/User/{LIST_ID}"), None),
        ("PUT", format!("/Plugins/SmartLists/User/{LIST_ID}"), list),
        (
            "DELETE",
            format!("/Plugins/SmartLists/User/{LIST_ID}?deleteJellyfinList=false"),
            None,
        ),
        (
            "POST",
            format!("/Plugins/SmartLists/User/{LIST_ID}/enable"),
            None,
        ),
        (
            "POST",
            format!("/Plugins/SmartLists/User/{LIST_ID}/disable"),
            None,
        ),
        (
            "POST",
            format!("/Plugins/SmartLists/User/{LIST_ID}/refresh"),
            None,
        ),
    ]
}

#[tokio::test]
async fn a_plain_user_reaches_every_user_route_as_themselves() {
    let fake = FakeLists::new(true);
    for (method, path, body) in user_requests() {
        let answer = send(as_user(fake.clone()), request(method, &path, body)).await;
        assert_eq!(answer.status, StatusCode::OK, "{method} {path}");
    }
    let list = json!({ "Type": "Playlist", "Name": "Mine" });
    assert_eq!(
        fake.calls(),
        vec![
            "user_page true".to_owned(),
            "user_lists true".to_owned(),
            format!("user_create_list true Some({list:?})"),
            "user_lists true".to_owned(),
            format!(
                "user_create_playlist true {}",
                json!({ "Name": "Mine", "MediaTypes": ["Movie"] })
            ),
            "user_fields true".to_owned(),
            "user_capabilities true".to_owned(),
            "user_refresh_all true".to_owned(),
            format!("user_get_list true {LIST_ID}"),
            format!("user_update_list true {LIST_ID} {list}"),
            format!("user_delete_list true {LIST_ID} false"),
            format!("user_enable_list true {LIST_ID}"),
            format!("user_disable_list true {LIST_ID}"),
            format!("user_refresh_list true {LIST_ID}"),
        ]
    );
}

#[tokio::test]
async fn an_api_key_reaches_the_user_routes_without_a_user() {
    let fake = FakeLists::new(true);
    let answer = send(
        as_admin(fake.clone()),
        request("GET", "/Plugins/SmartLists/User/Fields", None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(fake.calls(), vec!["user_fields false"]);
}

#[tokio::test]
async fn an_anonymous_caller_is_unauthorized_on_the_user_routes() {
    for (method, path, body) in user_requests() {
        let fake = FakeLists::new(true);
        let mut anonymous = request(method, &path, body);
        anonymous.headers_mut().remove("Authorization");
        let answer = send(fake_state().with_smart_lists(fake.clone()), anonymous).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(fake.calls(), Vec::<String>::new(), "{method} {path}");
    }
}

#[tokio::test]
async fn a_disabled_plugin_answers_not_found_on_the_user_routes() {
    for (method, path, body) in user_requests() {
        let fake = FakeLists::new(false);
        let answer = send(as_user(fake.clone()), request(method, &path, body)).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(fake.calls(), Vec::<String>::new(), "{method} {path}");
    }
}

#[tokio::test]
async fn the_page_is_written_with_its_content_type() {
    let fake = FakeLists::answering(
        true,
        SmartListsReply::content("text/html; charset=utf-8", "<html></html>"),
    );
    let answer = send(
        as_user(fake),
        request("GET", "/Plugins/SmartLists/Pages/UserPlaylists", None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.content_type.as_deref(),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(answer.body, json!("<html></html>"));
}

#[tokio::test]
async fn the_access_refusals_become_problems_and_forbid_stays_empty() {
    let refused = FakeLists::answering(
        true,
        SmartListsReply::json(
            403,
            json!({ "message": "The user page is currently disabled" }),
        ),
    );
    let answer = send(
        as_user(refused),
        request("GET", "/Plugins/SmartLists/User", None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.body["detail"], "The user page is currently disabled");
    let forbid = FakeLists::answering(true, SmartListsReply::forbid());
    let answer = send(
        as_user(forbid),
        request("GET", &format!("/Plugins/SmartLists/User/{LIST_ID}"), None),
    )
    .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.body, Value::Null);
}

#[test]
fn the_user_paths_match_ignoring_case() {
    for (sent, canonical) in [
        ("/plugins/smartlists/user", "/Plugins/SmartLists/User"),
        (
            "/plugins/smartlists/user/fields",
            "/Plugins/SmartLists/User/Fields",
        ),
        (
            "/plugins/smartlists/user/capabilities",
            "/Plugins/SmartLists/User/Capabilities",
        ),
        (
            "/plugins/smartlists/pages/userplaylists",
            "/Plugins/SmartLists/Pages/UserPlaylists",
        ),
        (
            "/plugins/smartlists/user/Abc/ENABLE",
            "/Plugins/SmartLists/User/Abc/enable",
        ),
    ] {
        assert_eq!(
            ferrofin_api::routes::canonicalize_path(sent).as_deref(),
            Some(canonical),
            "{sent}"
        );
    }
}

#[tokio::test]
async fn the_user_bodies_bind_as_their_parameters_do() {
    // `CreatePlaylistRequest request` is implicitly required (nullable
    // reference types), `[FromBody, Required] SmartListDto list` explicitly;
    // `SmartPlaylistDto? list` is not, so the service gets none.
    for (method, path, member) in [
        (
            "POST",
            "/Plugins/SmartLists/User/Playlists".to_owned(),
            "request",
        ),
        ("PUT", format!("/Plugins/SmartLists/User/{LIST_ID}"), "list"),
    ] {
        let fake = FakeLists::new(true);
        let answer = send(as_user(fake.clone()), request(method, &path, Some(""))).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{method} {path}");
        assert!(
            answer.body["errors"].get(member).is_some(),
            "{method} {path}: {}",
            answer.body
        );
        assert_eq!(fake.calls(), Vec::<String>::new());
    }
    let fake = FakeLists::new(true);
    let answer = send(
        as_user(fake.clone()),
        request("POST", "/Plugins/SmartLists/User", Some("")),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(fake.calls(), vec!["user_create_list true None"]);
}
