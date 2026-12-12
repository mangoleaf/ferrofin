//! A request pays the culture layer only for the names its scope owns.
//!
//! The request-culture layer runs on every API request: it picks the culture
//! and UI culture from the query string, the `.AspNetCore.Culture` cookie and
//! `Accept-Language`, runs the request in them and answers `Content-Language`.
//! It used to copy every candidate name, the matched catalog entry, the whole
//! `Accept-Language` list and the startup defaults, and the UI culture once
//! more for the header. This binary counts the heap allocations one request
//! makes on its own thread, with its own global allocator, once through the
//! culture layer and once through a pass-through layer in its place: the
//! difference is the layer's own. Keep this binary to one test: the counter is
//! process-wide.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::http::header::{ACCEPT_LANGUAGE, CONTENT_LANGUAGE};
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use axum::routing::get;
use ferrofin_api::test_support::with_request_culture;
use tower::ServiceExt as _;

thread_local! {
    /// Whether this thread's allocations are being counted.
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

/// Allocations (and reallocations) made by a counting thread.
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

/// The system allocator, counting what the current thread allocates while
/// [`COUNTING`] is set.
struct Counting;

impl Counting {
    fn count() {
        if COUNTING.try_with(Cell::get).unwrap_or(false) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// SAFETY: every call is forwarded unchanged to `System`; the counter is an
// atomic and the flag a const-initialised thread-local, neither allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Self::count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        Self::count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        Self::count();
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The routes, without a culture layer.
fn routes() -> Router {
    Router::new().route("/Items", get(|| async { "ok" }))
}

/// The layer standing in for the culture layer in the baseline.
async fn passthrough(req: Request, next: Next) -> Response {
    next.run(req).await
}

/// The allocations one `GET /Items?Limit=100` through `app`, with `language`
/// as its `Accept-Language`, makes on this thread, and its `Content-Language`.
async fn allocations(app: &Router, language: Option<&str>) -> (usize, Option<HeaderValue>) {
    let app = app.clone();
    let mut request = Request::builder().uri("/Items?Limit=100");
    if let Some(language) = language {
        request = request.header(ACCEPT_LANGUAGE, language);
    }
    let request = request.body(Body::empty()).expect("request builds");
    ALLOCATIONS.store(0, Ordering::Relaxed);
    COUNTING.with(|counting| counting.set(true));
    let response = app.oneshot(request).await;
    COUNTING.with(|counting| counting.set(false));
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    let response = response.expect("a router answers every request");
    (
        allocations,
        response.headers().get(CONTENT_LANGUAGE).cloned(),
    )
}

/// With no culture input and with a browser's `Accept-Language`, the layer
/// allocates only what the request's culture scope and its `Content-Language`
/// need, and still answers the selected culture.
#[tokio::test]
async fn the_culture_layer_allocates_only_what_the_request_scope_owns() {
    let cultured = with_request_culture(
        routes(),
        "en-US",
        vec!["en-US".into(), "sv".into(), "de-DE".into()],
    )
    .expect("en-US is a culture");
    let plain = routes().layer(from_fn(passthrough));
    // The layer's own allocations, at most; Accept-Language adds its three
    // parsed names and the list that holds them. Copying names the layer
    // already held used to make these 8 and 19.
    for (language, most) in [(None, 7), (Some("en-US,en;q=0.9,sv;q=0.8"), 12)] {
        // The first request loads the culture data, once per process.
        allocations(&cultured, language).await;
        allocations(&plain, language).await;
        let (baseline, untouched) = allocations(&plain, language).await;
        assert_eq!(untouched, None, "{language:?}");
        let (total, content_language) = allocations(&cultured, language).await;
        assert_eq!(
            content_language,
            Some(HeaderValue::from_static("en-US")),
            "{language:?}"
        );
        let own = total
            .checked_sub(baseline)
            .expect("the culture layer adds to a pass-through layer's allocations");
        assert!(
            own <= most,
            "{language:?}: the culture layer made {own} allocations of its own, more than {most}"
        );
    }
}
