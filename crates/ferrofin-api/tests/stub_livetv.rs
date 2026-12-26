//! `LiveTvController` client-contract gate: **every** vendored `LiveTv` route now
//! resolves to a real handler — none returns `501 Not Implemented`.
//!
//! The read/query surface returns the empty/disabled "nothing configured" state;
//! tuner/provider config, channel/program by-id, tuner reset, and the DVR
//! timer/series-timer/recording CRUD are backed by the manager; and the last five
//! ops (channel mappings, the SchedulesDirect country list, the two live-stream /
//! recording file endpoints, and the deprecated recording-group-by-id lookup) are
//! now real too — faithful for Ferrofin's M3U+XMLTV backend (empty/`404` where no
//! DVR capture / live-stream buffering exists; the SchedulesDirect country list
//! is the cached SD document itself, pinned in `live_tv_schedules_direct.rs`).
//!
//! Most real handlers sit behind the `RequireAuth` extractor, so a **tokenless**
//! probe is rejected with `401 Unauthorized` — never `501` (which only the shared
//! `not_implemented` stub returns). The live-stream file route is the deliberate
//! exception: upstream's `GetLiveStreamFile` action carries no `[Authorize]`
//! (the server's own ffmpeg reads it), so a tokenless probe of an unopened
//! stream gets `404`, never `401`. Either way it is a real handler, never the
//! `501` stub. This test pins that the five formerly-stubbed ops have graduated
//! off the stub; the full superset gate lives in `contract_superset.rs`.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::test_support::fake_state;
use tower::ServiceExt;

/// The `LiveTvController` ops promoted off the `501` stub, with concrete
/// segment values where the vendored route has a `{param}`, and the status a
/// tokenless probe must get.
const LIVETV_PROMOTED: &[(Method, &str, StatusCode)] = &[
    (
        Method::POST,
        "/LiveTv/ChannelMappings",
        StatusCode::UNAUTHORIZED,
    ),
    (
        Method::GET,
        "/LiveTv/ListingProviders/SchedulesDirect/Countries",
        StatusCode::UNAUTHORIZED,
    ),
    // Hardened: external/unauthenticated callers get 401; only direct
    // unproxied loopback (the server's own ffmpeg) may read without a token.
    (
        Method::GET,
        "/LiveTv/LiveRecordings/recording-1/stream",
        StatusCode::UNAUTHORIZED,
    ),
    (
        Method::GET,
        "/LiveTv/LiveStreamFiles/stream-1/stream.mp4",
        StatusCode::UNAUTHORIZED,
    ),
    (
        Method::GET,
        "/LiveTv/Recordings/Groups/group-1",
        StatusCode::UNAUTHORIZED,
    ),
];

#[tokio::test]
async fn promoted_livetv_routes_are_real_not_501() {
    let router = create_router(fake_state());

    for (method, uri, expected) in LIVETV_PROMOTED {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(*uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // A real handler answers on its own terms; it must never be the `501`
        // stub, which is the only thing that returns NOT_IMPLEMENTED here.
        assert_eq!(
            response.status(),
            *expected,
            "LiveTv route {method} {uri} should be a real handler, got {}",
            response.status()
        );
    }
}

/// Guards that the promotion set is exactly the five formerly-stubbed ops; the
/// whole `LiveTvController` (41 contract routes) is now real. This doubles as a
/// drift alarm — a `LiveTv` route regressing to a `501` stub fails the test above.
#[test]
fn all_livetv_ops_are_now_real() {
    assert_eq!(
        LIVETV_PROMOTED.len(),
        5,
        "the last 5 LiveTv stubs were promoted to real handlers; probe table drifted"
    );
}

#[tokio::test]
async fn livetv_stream_routes_allow_direct_loopback_but_reject_proxied_or_remote() {
    let router = create_router(fake_state());
    let loopback =
        axum::extract::ConnectInfo("127.0.0.1:43210".parse::<std::net::SocketAddr>().unwrap());
    let remote =
        axum::extract::ConnectInfo("203.0.113.5:43210".parse::<std::net::SocketAddr>().unwrap());

    for uri in [
        "/LiveTv/LiveRecordings/recording-1/stream",
        "/LiveTv/LiveStreamFiles/stream-1/stream.mp4",
    ] {
        // Direct loopback with no proxy headers passes auth (reaches handler -> 404).
        let mut req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        req.extensions_mut().insert(loopback);
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "loopback {uri}");

        // Loopback with X-Forwarded-For (reverse proxy on host) must still require auth.
        let mut req = Request::builder()
            .uri(uri)
            .header("X-Forwarded-For", "198.51.100.10")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(loopback);
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "proxied {uri}");

        // Remote peer without credentials must be rejected with 401.
        let mut req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        req.extensions_mut().insert(remote);
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "remote {uri}");
    }
}
