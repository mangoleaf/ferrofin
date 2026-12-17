//! The OpenSubtitles plugin's `ClientSideRateLimitedHandler`
//! (`ClientSideRateLimiter.cs`, jellyfin-plugin-opensubtitles `de36d5c`), which
//! every OpenSubtitles request goes through: the API's, a POST's included, and
//! the download link's. It sends at most 5 requests a second, waits out a
//! 429's backoff of up to 10 seconds and fails a request at once when the
//! backoff is longer, tries a request at most 3 times on a 429 or a 502, and
//! once the API answers `426 Upgrade Required` sends nothing more.
//!
//! It replaces the shared [`RateLimiter`](crate::rate_limit::RateLimiter) for
//! OpenSubtitles (owner decision D2, 2026-12-16), whose GET-only retries,
//! adaptive backoff, circuit and quota-header pacing it does not use. It keeps
//! what the shared one adds around the policy: the per-attempt timeout
//! ([`request_limits`]), the request metrics and the failure count
//! ([`count_request_failures`](crate::rate_limit::count_request_failures)).

use super::api_backoff::{ApiBackoff, RetryAfter};
use crate::rate_limit::{RequestError, request_limits};
use reqwest::StatusCode;
use reqwest::header::HeaderValue;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// The most tries of one request (`MaxAttempts`).
const MAX_ATTEMPTS: u32 = 3;

/// The longest backoff waited out in line (`_maxInlineWait`): past it, a
/// request fails without being sent until the backoff has passed.
const MAX_INLINE_WAIT: Duration = Duration::from_secs(10);

/// The requests a window lets through (`PermitLimit`).
const PERMITS: u32 = 5;

/// The window (`Window`).
const WINDOW: Duration = Duration::from_secs(1);

/// The most requests waiting for a later window (`QueueLimit`).
const QUEUE_LIMIT: usize = 1000;

/// The `x-reason` of a request refused unsent after a `426` (`Synthetic`).
const UPGRADE_REASON: &str =
    "This version of Ferrofin is no longer accepted by OpenSubtitles, please update Ferrofin";

/// The plugin's handler and its `FixedWindowRateLimiter`.
#[derive(Debug)]
pub(super) struct RateLimitedHandler {
    backoff: ApiBackoff,
    window: Mutex<FixedWindow>,
    /// Requests waiting for a later window.
    queued: AtomicUsize,
}

impl Default for RateLimitedHandler {
    fn default() -> Self {
        Self {
            backoff: ApiBackoff::default(),
            window: Mutex::new(FixedWindow {
                start: Instant::now(),
                used: 0,
            }),
            queued: AtomicUsize::new(0),
        }
    }
}

impl RateLimitedHandler {
    /// Whether OpenSubtitles refused this version (`ApiBackoff.UpgradeRequired`).
    pub(super) fn upgrade_required(&self) -> bool {
        self.backoff.upgrade_required()
    }

    /// Sends `request` under the policy. An HTTP answer, one the policy gave
    /// without sending included, is `Ok`; a transport failure is an error
    /// without the URL, which may carry the download link.
    pub(super) async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, RequestError> {
        let (http, request) = request.build_split();
        let mut request = request.map_err(|error| RequestError::Http(error.without_url()))?;
        request
            .timeout_mut()
            .get_or_insert(request_limits().timeout);
        // Each try owns its copy, so the futures borrow nothing (a borrowing
        // async closure is not `Send` enough for the provider's trait).
        self.send_with(|| {
            let attempt = request.try_clone();
            let http = http.clone();
            async move {
                let attempt = attempt.ok_or(RequestError::NotReplayable)?;
                http.execute(attempt)
                    .await
                    .map_err(|error| RequestError::Http(error.without_url()))
            }
        })
        .await
    }

    /// [`send`](Self::send) with `try_once` sending one try; counts the request
    /// in the provider metrics and, when it failed, into the caller's
    /// [`count_request_failures`](crate::rate_limit::count_request_failures).
    async fn send_with<Fut>(
        &self,
        try_once: impl Fn() -> Fut,
    ) -> Result<reqwest::Response, RequestError>
    where
        Fut: Future<Output = Result<reqwest::Response, RequestError>>,
    {
        let label = crate::metrics::provider_label("opensubtitles");
        tracing::debug!(
            provider = label,
            item_id = crate::rate_limit::request_item(),
            "metadata provider request"
        );
        let mut sent = 0;
        let result = self.attempts(try_once, &mut sent, label).await;
        let outcome = match &result {
            Ok(_) if sent == 0 => crate::metrics::RequestResult::Skipped,
            _ => crate::rate_limit::request_result(&result, sent),
        };
        crate::metrics::request_finished(label, outcome);
        let failed = match &result {
            Err(_) => true,
            Ok(response) => {
                crate::rate_limit::is_failure_status(response.status())
                    && !crate::rate_limit::is_redirect_to_follow(response)
            }
        };
        if failed {
            crate::rate_limit::note_request_failure();
        }
        result
    }

    /// `SendAsync`'s loop; `sent` counts the tries that went out.
    async fn attempts<Fut>(
        &self,
        try_once: impl Fn() -> Fut,
        sent: &mut u32,
        label: &'static str,
    ) -> Result<reqwest::Response, RequestError>
    where
        Fut: Future<Output = Result<reqwest::Response, RequestError>>,
    {
        let mut attempt = 0;
        loop {
            attempt += 1;
            if self.backoff.upgrade_required() {
                return Ok(synthetic(StatusCode::UPGRADE_REQUIRED, None));
            }
            let wait = self.backoff.remaining(Instant::now());
            if wait > MAX_INLINE_WAIT {
                return Ok(synthetic(StatusCode::TOO_MANY_REQUESTS, Some(wait)));
            }
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            if !self.acquire().await {
                // Only when the local queue is full.
                return Ok(synthetic(
                    StatusCode::TOO_MANY_REQUESTS,
                    Some(Duration::from_secs(1)),
                ));
            }
            if *sent > 0 {
                crate::metrics::retried(label);
            }
            *sent += 1;
            let response = try_once().await?;
            match response.status() {
                StatusCode::TOO_MANY_REQUESTS => {
                    let headers = response.headers();
                    let reset = headers
                        .get("ratelimit-reset")
                        .and_then(|value| value.to_str().ok());
                    let delay = self.backoff.on_rate_limited(
                        RetryAfter::from_headers(headers),
                        reset,
                        Instant::now(),
                    );
                    tracing::debug!(
                        delay_ms = delay.as_millis(),
                        "Rate limited by OpenSubtitles, backing off"
                    );
                    if attempt < MAX_ATTEMPTS && delay <= MAX_INLINE_WAIT {
                        continue;
                    }
                    return Ok(response);
                }
                StatusCode::BAD_GATEWAY if attempt < MAX_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(500) * attempt).await;
                }
                StatusCode::UPGRADE_REQUIRED => {
                    if self.backoff.on_upgrade_required() {
                        tracing::error!(
                            "OpenSubtitles no longer accepts this version of Ferrofin (426 \
                             Upgrade Required). Please update Ferrofin. No further OpenSubtitles \
                             requests will be made until it restarts"
                        );
                    }
                    return Ok(response);
                }
                _ => {
                    self.backoff.on_success();
                    return Ok(response);
                }
            }
        }
    }

    /// Waits for the window to let the request through (`AcquireAsync`);
    /// `false`, at once, when [`QUEUE_LIMIT`] requests are waiting already.
    async fn acquire(&self) -> bool {
        let now = Instant::now();
        let at = {
            // Counted under the window's lock, so the queue never passes its limit.
            let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(at) = window.reserve(now, self.queued.load(Ordering::SeqCst)) else {
                return false;
            };
            if at > now {
                self.queued.fetch_add(1, Ordering::SeqCst);
            }
            at
        };
        if at > now {
            let _waiting = Waiting(&self.queued);
            tokio::time::sleep_until(at).await;
        }
        true
    }
}

/// Sends a request built in the usual chain through a [`RateLimitedHandler`].
pub(super) trait HandledRequest {
    /// [`RateLimitedHandler::send`].
    async fn send_handled(
        self,
        handler: &RateLimitedHandler,
    ) -> Result<reqwest::Response, RequestError>;
}

impl HandledRequest for reqwest::RequestBuilder {
    async fn send_handled(
        self,
        handler: &RateLimitedHandler,
    ) -> Result<reqwest::Response, RequestError> {
        handler.send(self).await
    }
}

/// The fixed window: when the current one started, and how many requests it
/// let through.
#[derive(Debug)]
struct FixedWindow {
    start: Instant,
    used: u32,
}

impl FixedWindow {
    /// When a request asking at `now` may be sent: in the window running
    /// then, or the first later one with room (oldest first); `None` when it
    /// would wait and `queued` requests wait already.
    // shortcut: a request dropped while it waits keeps its place, so the
    // windows after it let one fewer through; take reservations back if
    // cancelled requests ever matter.
    fn reserve(&mut self, now: Instant, queued: usize) -> Option<Instant> {
        if now >= self.start + WINDOW {
            self.start = now;
            self.used = 0;
        }
        let waits = self.used == PERMITS || self.start > now;
        if waits && queued >= QUEUE_LIMIT {
            return None;
        }
        if self.used == PERMITS {
            self.start += WINDOW;
            self.used = 0;
        }
        self.used += 1;
        Some(self.start.max(now))
    }
}

/// A request waiting for its window, counted until it stops waiting.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An answer the handler gives without sending (`Synthetic`): a 429 says how
/// long the backoff has left in `Retry-After` and `x-reason`, a 426 says to
/// update in `x-reason`. Its body is empty, so callers read the `x-reason`,
/// as the plugin's `ApiResponse` does.
fn synthetic(status: StatusCode, retry_after: Option<Duration>) -> reqwest::Response {
    let mut response = http::Response::new(String::new());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if let Some(wait) = retry_after {
        let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        headers.insert(reqwest::header::RETRY_AFTER, HeaderValue::from(seconds));
        let reason = format!(
            "Rate limited by OpenSubtitles, backing off for {:.0} more seconds",
            wait.as_secs_f64()
        );
        if let Ok(reason) = HeaderValue::try_from(reason) {
            headers.insert("x-reason", reason);
        }
    } else if status == StatusCode::UPGRADE_REQUIRED {
        headers.insert("x-reason", HeaderValue::from_static(UPGRADE_REASON));
    }
    reqwest::Response::from(response)
}

/// Upstream's `ClientSideRateLimitedHandlerTests`, then Ferrofin's own, in
/// virtual time.
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Upstream's `FakeHandler`: answers its replies in order, then the
    /// last again, and records when each call came.
    struct FakeHandler {
        replies: Mutex<VecDeque<(u16, Option<&'static str>)>>,
        last: (u16, Option<&'static str>),
        calls: Mutex<Vec<Instant>>,
    }

    impl FakeHandler {
        fn new(replies: &[(u16, Option<&'static str>)]) -> Self {
            Self {
                replies: Mutex::new(replies.iter().copied().collect()),
                last: *replies.last().unwrap(),
                calls: Mutex::default(),
            }
        }

        fn respond(&self) -> reqwest::Response {
            self.calls.lock().unwrap().push(Instant::now());
            let (status, retry_after) = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(self.last);
            let mut response = http::Response::new(String::new());
            *response.status_mut() = StatusCode::from_u16(status).unwrap();
            if let Some(retry_after) = retry_after {
                response.headers_mut().insert(
                    reqwest::header::RETRY_AFTER,
                    HeaderValue::from_static(retry_after),
                );
            }
            response.into()
        }

        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        /// The time between each call and the one before.
        fn gaps(&self) -> Vec<Duration> {
            self.calls
                .lock()
                .unwrap()
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .collect()
        }
    }

    async fn get(handler: &RateLimitedHandler, inner: &FakeHandler) -> reqwest::Response {
        handler
            .send_with(|| std::future::ready(Ok(inner.respond())))
            .await
            .expect("an answer")
    }

    #[tokio::test(start_paused = true)]
    async fn short_retry_after_is_waited_out_and_retried() {
        let inner = FakeHandler::new(&[(429, Some("0")), (200, None)]);
        let handler = RateLimitedHandler::default();

        let response = get(&handler, &inner).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(inner.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn long_retry_after_fails_fast_without_sending_further_requests() {
        let inner = FakeHandler::new(&[(429, Some("300"))]);
        let handler = RateLimitedHandler::default();

        let first = get(&handler, &inner).await;
        let (second, failures) =
            crate::rate_limit::count_request_failures(get(&handler, &inner)).await;

        assert_eq!(first.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(inner.calls(), 1);
        assert_eq!(second.headers()[reqwest::header::RETRY_AFTER], "300");
        assert_eq!(
            second.headers()["x-reason"],
            "Rate limited by OpenSubtitles, backing off for 300 more seconds"
        );
        assert_eq!(failures, 1, "a refusal unsent is a failed request");
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_rate_limit_is_retried_a_bounded_number_of_times() {
        let inner = FakeHandler::new(&[(429, Some("0"))]);
        let handler = RateLimitedHandler::default();

        let response = get(&handler, &inner).await;

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(inner.calls(), 3);
        assert_eq!(
            inner.gaps(),
            [Duration::from_secs(1), Duration::from_secs(2)],
            "1 s, then 2 s"
        );
    }

    /// Also B8's "logged once": the second request never reaches the API.
    #[tokio::test(start_paused = true)]
    async fn upgrade_required_stops_all_further_requests() {
        use crate::log_capture::{LogBuffer, init_log_capture};
        use tracing::instrument::WithSubscriber as _;
        init_log_capture();
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(logs.clone())
            .finish();
        let inner = FakeHandler::new(&[(426, None)]);
        let handler = RateLimitedHandler::default();

        let (first, second) = async { (get(&handler, &inner).await, get(&handler, &inner).await) }
            .with_subscriber(subscriber)
            .await;

        assert_eq!(first.status(), StatusCode::UPGRADE_REQUIRED);
        assert_eq!(second.status(), StatusCode::UPGRADE_REQUIRED);
        assert_eq!(second.headers()["x-reason"], UPGRADE_REASON);
        assert!(handler.upgrade_required());
        assert_eq!(inner.calls(), 1);
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logs.matches("ERROR").count(), 1, "{logs}");
        assert!(logs.contains("Please update Ferrofin"), "{logs}");
    }

    /// B8: a 502 is tried again after 500 ms, then after 1 s; the third is
    /// the answer.
    #[tokio::test(start_paused = true)]
    async fn a_bad_gateway_is_retried_after_half_a_second_then_a_second() {
        let inner = FakeHandler::new(&[(502, None), (502, None), (200, None)]);
        let handler = RateLimitedHandler::default();
        assert_eq!(get(&handler, &inner).await.status(), StatusCode::OK);
        assert_eq!(
            inner.gaps(),
            [Duration::from_millis(500), Duration::from_secs(1)]
        );

        let inner = FakeHandler::new(&[(502, None)]);
        assert_eq!(
            get(&handler, &inner).await.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(inner.calls(), 3);
    }

    /// Any answer but a 429 starts the doubling over; a 500 is not tried again.
    #[tokio::test(start_paused = true)]
    async fn another_status_resets_the_doubling() {
        let handler = RateLimitedHandler::default();
        let inner = FakeHandler::new(&[(429, None), (500, None)]);
        assert_eq!(
            get(&handler, &inner).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(inner.calls(), 2);

        let inner = FakeHandler::new(&[(429, None), (200, None)]);
        get(&handler, &inner).await;
        assert_eq!(inner.gaps(), [Duration::from_secs(1)], "1 s again, not 2 s");
    }

    /// `FixedWindowRateLimiter`: 5 requests a second, the rest waiting for
    /// a later window, oldest first.
    #[tokio::test(start_paused = true)]
    async fn five_requests_go_per_second() {
        let handler = RateLimitedHandler::default();
        let inner = FakeHandler::new(&[(200, None)]);
        let start = Instant::now();

        let sends = (0..11).map(|_| get(&handler, &inner));
        futures_util::future::join_all(sends).await;

        let sent: Vec<Duration> = inner
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect();
        let at = |seconds| Duration::from_secs(seconds);
        assert_eq!(
            sent,
            [
                at(0),
                at(0),
                at(0),
                at(0),
                at(0),
                at(1),
                at(1),
                at(1),
                at(1),
                at(1),
                at(2)
            ]
        );
    }

    /// `QueueLimit`: with 1000 requests waiting, the next is refused at once.
    #[test]
    fn a_full_queue_refuses_a_request_that_would_wait() {
        let now = Instant::now();
        let mut window = FixedWindow {
            start: now,
            used: PERMITS,
        };
        assert_eq!(window.reserve(now, QUEUE_LIMIT), None);
        assert_eq!(window.reserve(now, QUEUE_LIMIT - 1), Some(now + WINDOW));
        let mut fresh = FixedWindow {
            start: now,
            used: 0,
        };
        assert_eq!(fresh.reserve(now, QUEUE_LIMIT), Some(now), "room now");
    }
}
