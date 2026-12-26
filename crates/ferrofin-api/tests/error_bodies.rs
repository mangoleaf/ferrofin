//! The body of a failed request, through the router: each way Jellyfin's C#
//! fails has its own (the table in `ferrofin_api::error`), and every expected
//! body here was measured on Jellyfin 12.4.

use axum::body::Body;
use axum::http::{Request, header};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeSystem, ItemsLibrary, authed_fake_state, elevated_fake_state, elevated_state_with,
    fake_state, minimal_base_item,
};
use rstest::rstest;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

/// An administrator over a library whose one item is id 1.
fn one_item() -> AppState {
    let item = minimal_base_item(Uuid::from_u128(1), "Movie", "Movie");
    elevated_state_with(Arc::new(ItemsLibrary(vec![item])), Arc::new(FakeSystem))
}

/// Sends `method uri` and returns the status, the content type and the body,
/// a problem document's `traceId` left out.
async fn send(state: AppState, method: &str, uri: &str) -> (u16, String, String) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    let response = create_router(state)
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map_or("", |value| value.to_str().expect("ascii"))
        .to_owned();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = String::from_utf8(body.to_vec()).expect("utf-8");
    let body = match body.split_once(r#","traceId":""#) {
        // `errors` stands before the id, `detail` too.
        Some((document, _)) => format!("{document}}}"),
        None => body,
    };
    (status, content_type, body)
}

const JSON: &str = "application/json; charset=utf-8";

#[rstest]
// `ArgumentNullException` in `ChannelManager`, caught by `ExceptionMiddleware`.
#[case::thrown(
    elevated_fake_state(),
    "GET",
    "/Channels/9c4e63f1031b4f25988b4f7d78a8b53e/Features",
    400,
    "text/plain",
    "Error processing request."
)]
// `NotFound()`.
#[case::not_found(
    one_item(),
    "GET",
    "/Items/9c4e63f1031b4f25988b4f7d78a8b53e/Images",
    404,
    JSON,
    r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.5","title":"Not Found","status":404}"#
)]
// The model binder, on a route value.
#[case::route_value(
    elevated_fake_state(),
    "GET",
    "/Items/nope/Images",
    400,
    JSON,
    r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.1","title":"One or more validation errors occurred.","status":400,"errors":{"itemId":["The value \u0027nope\u0027 is not valid."]}}"#
)]
// `BadRequest("Incorrect ContentType.")`.
#[case::message(
    one_item(),
    "POST",
    "/Items/00000000000000000000000000000001/Images/Primary",
    400,
    JSON,
    r#""Incorrect ContentType.""#
)]
// The authentication handler's challenge.
#[case::no_token(fake_state(), "GET", "/Items/Counts", 401, "", "")]
// The authorization policy's refusal.
#[case::not_an_administrator(authed_fake_state(), "GET", "/System/Logs", 403, "", "")]
// No action for the path.
#[case::no_route(elevated_fake_state(), "GET", "/No/Such/Route", 404, "", "")]
#[tokio::test]
async fn each_way_to_fail_has_jellyfins_body(
    #[case] state: AppState,
    #[case] method: &str,
    #[case] uri: &str,
    #[case] status: u16,
    #[case] content_type: &str,
    #[case] body: &str,
) {
    assert_eq!(
        send(state, method, uri).await,
        (status, content_type.to_owned(), body.to_owned()),
        "{method} {uri}"
    );
}
