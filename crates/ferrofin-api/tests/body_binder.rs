//! The request-body binder, over real routes.
//!
//! This is a CLASS test, not a per-handler one, because the defect it pins was
//! a class defect: every body-taking route in the server bound with
//! `axum::Json`, whose rejection is `422` and `text/plain`, where every Jellyfin
//! controller answers `400` with a `ValidationProblemDetails` document
//! (`[ApiController]` on `BaseJellyfinApiController`, v10.11.8
//! Jellyfin.Api/BaseJellyfinApiController.cs:12-18, with no
//! `InvalidModelStateResponseFactory` anywhere in the tree to change it).
//!
//! The matrix below is the one measured against a live Jellyfin 10.11.8 on the
//! parity pair; the routes are chosen from three different controllers so a
//! regression that re-introduces `axum::Json` in one file still fails here.
//!
//! Two of the cases are named regression pins for `POST /LiveTv/Programs`:
//! `{"SortBy":["NotASort"]}` (the 422→400 half) and `["StartDate"]` (the
//! silently-accepted half — serde's derived `Deserialize` binds a JSON sequence
//! to a struct positionally, so Ferrofin used to answer that malformed body
//! **200 with the whole guide**).

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{authed_fake_state_with_policy, elevated_fake_state};
use ferrofin_model::users::UserPolicy;
use tower::ServiceExt;

/// A stock account: Live TV access granted, management withheld — the seeded
/// Jellyfin defaults (`UserEntityExtensions.cs:187-188`), so the
/// `RequireLiveTvAccess` gate in front of `POST /LiveTv/Programs` lets the
/// request reach the BINDER, which is what these tests are about.
///
/// No Live TV manager is wired: `query_programs_inner` answers an empty
/// `QueryResult` when `state.live_tv` is `None`, which makes a well-formed body
/// a clean `200` with no stub to write.
fn state() -> AppState {
    authed_fake_state_with_policy(UserPolicy {
        enable_live_tv_access: true,
        enable_remote_access: true,
        ..UserPolicy::default()
    })
}

/// One POST, returning `(status, content-type, body)`.
async fn post(
    uri: &str,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> (StatusCode, String, String) {
    post_to(state(), uri, content_type, body).await
}

/// [`post`] on the router over `state`.
async fn post_to(
    state: AppState,
    uri: &str,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> (StatusCode, String, String) {
    let mut request = Request::builder().method("POST").uri(uri);
    if let Some(ct) = content_type {
        request = request.header(header::CONTENT_TYPE, ct);
    }
    let response = create_router(state)
        .oneshot(request.body(body.into()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let ct = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, ct, String::from_utf8_lossy(&bytes).into_owned())
}

/// gl-24: a body past what a route reads (axum's 2 MiB default on every route
/// that is no upload, less on an anonymous one) is a `413`, not a `400` whose
/// `errors` claim the body is required.
#[tokio::test]
async fn a_body_past_the_routes_limit_is_413_not_a_missing_body() {
    for uri in ROUTES {
        let body = format!(r#"{{"Username":"{}"}}"#, "a".repeat(3 * 1024 * 1024));
        let response = create_router(state())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(*uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(" field is required."), "{uri}: {text}");
    }
}

/// gl-1488: Ferrofin reads at most 64 KiB on the sign-in, password and setup
/// routes, so a caller who has not signed in cannot make it hold and parse
/// 2 MiB. The blanks after the object are JSON's own, so only the size differs.
#[rstest::rstest]
#[tokio::test]
async fn an_anonymous_json_route_reads_at_most_64_kib(
    #[values(
        "/Users/AuthenticateByName",
        "/Users/AuthenticateWithQuickConnect",
        "/Users/ForgotPassword",
        "/Users/ForgotPassword/Pin",
        "/Startup/Configuration",
        "/Startup/RemoteAccess",
        "/Startup/User"
    )]
    uri: &str,
) {
    const LIMIT: usize = 64 * 1024;
    let post_blank = |len: usize| {
        let body = format!("{{}}{}", " ".repeat(len - "{}".len()));
        post(uri, Some("application/json"), body)
    };
    let (status, _, payload) = post_blank(LIMIT + 1).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{payload}");
    let (status, _, payload) = post_blank(LIMIT).await;
    assert_ne!(status, StatusCode::PAYLOAD_TOO_LARGE, "{payload}");
}

/// gl-1488: a body of more than 262,144 JSON values is a `400`. The values sit
/// in a member the DTO ignores, so nothing but the budget can refuse them. The
/// longest list a client sends, the Guids that fill a 2 MiB body, still binds.
#[tokio::test]
async fn a_body_of_too_many_values_is_a_validation_problem() {
    let programs = |member: &str, value: &str, count: usize| {
        let values = vec![value; count].join(",");
        post(
            "/LiveTv/Programs",
            Some("application/json"),
            format!(r#"{{"{member}":[{values}]}}"#),
        )
    };
    let (status, _, payload) = programs("Unknown", "0", 300_000).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}");
    assert!(payload.contains(r#""errors":{"$":["#), "{payload}");

    let guid = r#""11111111-1111-1111-1111-111111111111""#;
    let (status, _, payload) = programs("ChannelIds", guid, 53_000).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
}

/// The three routes the matrix runs over, one per controller. `/LiveTv/Programs`
/// is the op this was measured on; the other two are anonymous, so a failure
/// there cannot be blamed on the auth stub.
const ROUTES: &[&str] = &[
    "/LiveTv/Programs",
    "/Users/AuthenticateByName",
    "/Users/ForgotPassword",
];

/// gl-1161: beside the complaint, ASP.NET files an entry under the action's C#
/// `[FromBody]` parameter name, and none for a nullable parameter. Every case
/// was measured on Jellyfin 12.4.0: the `errors` keys and the parameter's
/// message are its own (the complaints' text is Ferrofin's).
#[rstest::rstest]
// `ForgotPassword([FromBody, Required] ForgotPasswordDto forgotPasswordRequest)`.
#[case::empty(false, "/Users/ForgotPassword", "", "", Some("forgotPasswordRequest"))]
// gl-1674: a blank body is read and is no JSON, so it is a syntax error, not
// an empty body, required or not.
#[case::blank(
    false,
    "/Users/ForgotPassword",
    "   ",
    "$",
    Some("forgotPasswordRequest")
)]
#[case::blank_required_but_empty_allowed(
    false,
    "/Playlists/00000000000000000000000000000001/Users/00000000000000000000000000000002",
    "\n",
    "$",
    Some("updatePlaylistUserRequest")
)]
#[case::blank_nullable(
    false,
    "/Items/00000000000000000000000000000001/PlaybackInfo",
    "   ",
    "$",
    None
)]
// A left-out C# `required` member, refused by the handler's own check.
#[case::member_left_out(
    false,
    "/Users/ForgotPassword",
    "{}",
    "$",
    Some("forgotPasswordRequest")
)]
#[case::pin_member_left_out(
    false,
    "/Users/ForgotPassword/Pin",
    r#"{"EnteredUsername":"bob"}"#,
    "$",
    Some("forgotPasswordPinRequest")
)]
#[case::wrong_kind(false, "/Users/AuthenticateByName", "5", "$", Some("request"))]
// `GetPrograms([FromBody] GetProgramsDto body)`: implicitly required.
#[case::named_body(false, "/LiveTv/Programs", "[]", "$", Some("body"))]
// `[FromBody(EmptyBodyBehavior = EmptyBodyBehavior.Allow), Required]`.
#[case::required_but_empty_allowed(
    false,
    "/Playlists/00000000000000000000000000000001/Users/00000000000000000000000000000002",
    "[]",
    "$",
    Some("updatePlaylistUserRequest")
)]
// `[FromBody(EmptyBodyBehavior = EmptyBodyBehavior.Allow)] PlaybackInfoDto?`.
#[case::nullable(
    false,
    "/Items/00000000000000000000000000000001/PlaybackInfo",
    "[]",
    "$",
    None
)]
#[case::sequence(true, "/ScheduledTasks/task/Triggers", "", "", Some("triggerInfos"))]
#[case::any_shape(true, "/System/Configuration/network", "{", "$", Some("configuration"))]
#[tokio::test]
async fn a_body_that_fails_to_bind_names_the_actions_parameter(
    #[case] admin: bool,
    #[case] uri: &str,
    #[case] body: &'static str,
    #[case] complaint: &str,
    #[case] parameter: Option<&str>,
) {
    let state = if admin {
        elevated_fake_state()
    } else {
        state()
    };
    let (status, _, payload) = post_to(state, uri, Some("application/json"), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}");
    let document: serde_json::Value = serde_json::from_str(&payload).expect("a problem document");
    let errors = document["errors"].as_object().expect("errors");
    let mut keys: Vec<&str> = errors.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut expected: Vec<&str> = std::iter::once(complaint).chain(parameter).collect();
    expected.sort_unstable();
    assert_eq!(keys, expected, "{payload}");
    if let Some(name) = parameter {
        assert_eq!(
            errors[name],
            serde_json::json!([format!("The {name} field is required.")]),
            "{payload}"
        );
    }
}

/// `StartRestoreBackup([FromBody, BindRequired] BackupRestoreRequestDto
/// archiveRestoreDto)`: `[BindRequired]` words the entry its own way
/// (measured on Jellyfin 12.4.0).
#[tokio::test]
async fn a_bind_required_body_names_its_parameter_in_its_own_words() {
    let (status, _, payload) = post_to(
        elevated_fake_state(),
        "/Backup/Restore",
        Some("application/json"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}");
    let document: serde_json::Value = serde_json::from_str(&payload).expect("a problem document");
    assert_eq!(
        document["errors"],
        serde_json::json!({
            "": ["A non-empty request body is required."],
            "archiveRestoreDto": [
                "A value for the 'archiveRestoreDto' parameter or property was not provided."
            ],
        })
    );
}

/// Every body whose SHAPE the binder refuses is `400` with a
/// `ValidationProblemDetails` document — never axum's `422 text/plain`.
///
/// These bodies are DTO-independent, so the same matrix runs over three
/// controllers: a regression that re-introduces `axum::Json` in one handler
/// file still fails here.
#[tokio::test]
async fn a_malformed_body_is_a_validation_problem_not_a_422() {
    let bodies: &[(&str, &'static str)] = &[
        ("empty", ""),
        ("blank", "   "),
        ("truncated", "{"),
        ("null", "null"),
        ("a number", "5"),
        // The silently-accepted half: serde's derived `Deserialize` binds a
        // JSON sequence to a struct positionally, so before the shared binder
        // `POST /LiveTv/Programs` answered `[]` with 200 and the whole guide.
        ("a sequence", "[]"),
        ("a non-empty sequence", r#"["StartDate"]"#),
    ];
    for uri in ROUTES {
        for (label, body) in bodies {
            assert_validation_problem(uri, label, body).await;
        }
    }
}

/// …and so is a member the DTO's own types cannot take. Pinned on
/// `POST /LiveTv/Programs`, the op this class defect was measured on: measured
/// against Jellyfin 10.11.8, `{"SortBy":["NotASort"]}` is 400 with
/// `"$[0]": ["The JSON value could not be converted to
/// Jellyfin.Data.Enums.ItemSortBy…"]`, where Ferrofin answered 422 `text/plain`.
#[tokio::test]
async fn a_member_the_dto_cannot_take_is_a_validation_problem() {
    for (label, body) in [
        ("an unknown enum variant", r#"{"SortBy":["NotASort"]}"#),
        ("a member of the wrong type", r#"{"Limit":"abc"}"#),
        ("a malformed guid", r#"{"ChannelIds":["nope"]}"#),
    ] {
        assert_validation_problem("/LiveTv/Programs", label, body).await;
    }
}

/// Asserts the full 400 contract for one (route, body).
async fn assert_validation_problem(uri: &str, label: &str, body: &'static str) {
    let (status, content_type, payload) = post(uri, Some("application/json"), body).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{uri} with {label}: ASP.NET's model binder answers 400, not {status}"
    );
    assert_eq!(
        content_type, "application/json; charset=utf-8",
        "{uri} with {label}: the problem document is JSON, not text/plain"
    );
    let document: serde_json::Value =
        serde_json::from_str(&payload).expect("a JSON problem document");
    assert_eq!(document["status"], 400, "{uri} with {label}");
    assert_eq!(
        document["title"], "One or more validation errors occurred.",
        "{uri} with {label}"
    );
    assert!(
        document["errors"].is_object(),
        "{uri} with {label}: a validation problem names what failed"
    );
}

/// A body that is not JSON at all — or carries no content type — is `415`,
/// also as a problem document.
#[tokio::test]
async fn a_wrong_content_type_is_an_unsupported_media_type_problem() {
    for uri in ROUTES {
        for content_type in [None, Some("text/plain"), Some("application/xml")] {
            let (status, ct, payload) = post(uri, content_type, "{}").await;
            assert_eq!(
                status,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{uri} with content-type {content_type:?}"
            );
            assert_eq!(ct, "application/json; charset=utf-8");
            let document: serde_json::Value =
                serde_json::from_str(&payload).expect("a JSON problem document");
            assert_eq!(document["status"], 415);
            assert_eq!(document["title"], "Unsupported Media Type");
        }
    }
}

/// An OPTIONAL body (`[FromBody] T? dto`) is a different rule and is measured
/// separately: ASP.NET only selects an input formatter when there is something
/// to read, so an EMPTY body binds to null whatever the content type says.
///
/// Measured on Jellyfin 10.11.8, `POST /Items/{id}/PlaybackInfo`
/// (`[FromBody] PlaybackInfoDto?`): `text/plain` with an empty body is 200,
/// `text/plain` with `{}` is 415, `null` and `{}` are both 200, `[]` is 400.
/// A blank body is something to read (gl-1674, measured on Jellyfin 12.4.0):
/// 400 with a JSON content type, 415 with `text/plain`.
/// This test drives the extractor directly, because the optional-body routes in
/// the router all need a real item behind them.
#[tokio::test]
async fn an_optional_body_binds_nothing_to_none_whatever_the_content_type() {
    use axum::extract::{FromRequest, Request};
    use ferrofin_api::extract::JsonBody;

    #[derive(Debug, serde::Deserialize, Default)]
    #[serde(rename_all = "PascalCase", default)]
    struct Dto {
        max_streaming_bitrate: Option<i64>,
    }

    async fn optional(content_type: &str, body: &'static str) -> Result<Option<Dto>, StatusCode> {
        let request = Request::builder()
            .method("POST")
            .uri("/")
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        match <Option<JsonBody<Dto>> as FromRequest<()>>::from_request(request, &()).await {
            Ok(bound) => Ok(bound.map(|JsonBody(dto)| dto)),
            Err(rejection) => Err(rejection.into_response().status()),
        }
    }
    use axum::response::IntoResponse;

    // Nothing to read → null, whatever the content type claims.
    for content_type in ["application/json", "text/plain"] {
        assert!(
            optional(content_type, "").await.expect("bound").is_none(),
            "{content_type} with an empty body binds to null"
        );
    }
    // A blank body is something to read: no JSON in it, or no formatter.
    assert_eq!(
        optional("application/json", "   ").await.unwrap_err(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        optional("text/plain", "   ").await.unwrap_err(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    // …and `null` is "nothing" too, on a JSON content type.
    assert!(
        optional("application/json", "null")
            .await
            .expect("bound")
            .is_none()
    );
    // Something to read on a content type no formatter claims → 415.
    assert_eq!(
        optional("text/plain", "{}").await.unwrap_err(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    // Something to read that the DTO cannot take → 400, not "no body supplied".
    assert_eq!(
        optional("application/json", "[]").await.unwrap_err(),
        StatusCode::BAD_REQUEST
    );
    // …and a real body binds.
    let dto = optional("application/json", r#"{"MaxStreamingBitrate":42}"#)
        .await
        .expect("bound")
        .expect("present");
    assert_eq!(dto.max_streaming_bitrate, Some(42));
}

/// …and a well-formed body still reaches the handler. Without this the two
/// tests above would pass just as well on a server that rejected everything.
#[tokio::test]
async fn a_well_formed_body_still_binds() {
    let (status, _, payload) = post(
        "/LiveTv/Programs",
        Some("application/json"),
        r#"{"SortBy":["StartDate"],"Limit":5}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    // The charset suffix is accepted too — clients send it.
    let (status, ..) = post(
        "/LiveTv/Programs",
        Some("application/json; charset=utf-8"),
        "{}",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
