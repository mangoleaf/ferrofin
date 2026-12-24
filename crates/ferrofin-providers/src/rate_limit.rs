//! Shared request pacing and retry handling for metadata providers.
//!
//! Create one limiter per provider quota (usually API host/account), and clone
//! it for callers sharing that quota. Clones share state; unrelated instances
//! are independent. Callers supply their own request headers, credentials and
//! minimum interval. Only replayable GET requests are retried; other methods
//! are sent once while sharing quota/cooldown tracking. An answer can also be
//! kept on disk and reused for a while instead of a request
//! (`RateLimiter::get_json_cached`).

use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tokio::sync::Mutex;
use tokio::time::Instant;

const GET_ATTEMPTS: u32 = 4;
const BACKOFF_CAP: Duration = Duration::from_mins(1);
const OPEN_AFTER_FAILURES: u32 = 6;
const RECOVERY_SUCCESSES: u32 = 5;
const RECOVERY_QUIET: Duration = Duration::from_mins(1);

/// Test-only hooks for crates whose tests drive provider clients against a
/// fake server. Behind the `test-util` feature, which only `[dev-dependencies]`
/// enable.
#[cfg(feature = "test-util")]
pub mod test_support {
    use std::sync::atomic::{AtomicBool, Ordering};

    pub(super) static SKIP_BACKOFF: AtomicBool = AtomicBool::new(false);

    /// Stops every [`RateLimiter`](super::RateLimiter) in this process from
    /// waiting out failure backoff and its jitter. Every retry is still sent.
    /// Pacing intervals and server cooldowns (`Retry-After`, quota headers)
    /// still apply. A circuit still opens, but only until the next paced send
    /// (the caller's interval or the server's cooldown, whichever is later).
    /// With neither, it does not hold.
    ///
    /// Call it at the start of a test that checks what an endpoint or a scan
    /// does when a provider fails. Retry, backoff and circuit behaviour is
    /// tested in this module's own suite, in virtual time.
    ///
    /// The switch is process-wide. nextest runs each test in its own process,
    /// but plain `cargo test` runs a test binary's tests as threads of one
    /// process, so the switch reaches every test in the binary of a test that
    /// calls it. A crate whose tests call it must not assert real backoff or
    /// circuit timing anywhere.
    pub fn skip_backoff() {
        SKIP_BACKOFF.store(true, Ordering::Relaxed);
    }
}

/// Whether a test called [`test_support::skip_backoff`].
#[cfg(feature = "test-util")]
fn backoff_skipped() -> bool {
    test_support::SKIP_BACKOFF.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether a test called `test_support::skip_backoff`: never, without `test-util`.
#[cfg(not(feature = "test-util"))]
const fn backoff_skipped() -> bool {
    false
}

/// Bytes in a MiB, the unit of [`RequestLimits::DOWNLOAD_MAX_MB`].
const MIB: u64 = 1024 * 1024;

/// The default per-attempt timeout, the longest pending pacing or quota wait
/// and the largest download that every [`RateLimiter`] applies. The server
/// sets them from its configuration ([`set_request_limits`]) for each of its
/// lifetimes; until then, and in tests, the defaults apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestLimits {
    /// Per-attempt HTTP timeout; a request that sets its own keeps it. It runs
    /// to the end of the body, so it also ends a body that stops arriving.
    pub timeout: Duration,
    /// Longest pending pacing or quota wait before a lookup is skipped.
    pub max_wait: Duration,
    /// Most bytes a provider response body may hold (`image_download_max_mb`).
    pub download_max_bytes: u64,
}

impl RequestLimits {
    /// The default timeout, in seconds.
    pub const DEFAULT_TIMEOUT_SECONDS: u64 = 20;
    /// The default maximum wait, in seconds.
    pub const DEFAULT_MAX_WAIT_SECONDS: u64 = 60;
    /// The seconds the timeout may take.
    pub const TIMEOUT_SECONDS: RangeInclusive<u64> = 10..=60;
    /// The seconds the maximum wait may take.
    pub const MAX_WAIT_SECONDS: RangeInclusive<u64> = 30..=300;
    /// `image_download_max_mb`'s default.
    pub const DEFAULT_DOWNLOAD_MAX_MB: u32 = 64;
    /// The values `image_download_max_mb` takes.
    pub const DOWNLOAD_MAX_MB: RangeInclusive<u32> = 16..=256;

    /// The limits from the settings' units, each clamped to its range
    /// ([`Self::TIMEOUT_SECONDS`], [`Self::MAX_WAIT_SECONDS`],
    /// [`Self::DOWNLOAD_MAX_MB`]).
    #[must_use]
    pub fn from_settings(timeout: u64, max_wait: u64, download_max_mb: u32) -> Self {
        let clamp = |seconds: u64, range: RangeInclusive<u64>| {
            Duration::from_secs(seconds.clamp(*range.start(), *range.end()))
        };
        let download_max_mb =
            download_max_mb.clamp(*Self::DOWNLOAD_MAX_MB.start(), *Self::DOWNLOAD_MAX_MB.end());
        Self {
            timeout: clamp(timeout, Self::TIMEOUT_SECONDS),
            max_wait: clamp(max_wait, Self::MAX_WAIT_SECONDS),
            download_max_bytes: u64::from(download_max_mb) * MIB,
        }
    }
}

impl Default for RequestLimits {
    fn default() -> Self {
        Self::from_settings(
            Self::DEFAULT_TIMEOUT_SECONDS,
            Self::DEFAULT_MAX_WAIT_SECONDS,
            Self::DEFAULT_DOWNLOAD_MAX_MB,
        )
    }
}

/// [`RequestLimits::timeout`] in force, in seconds.
static TIMEOUT_SECONDS: AtomicU64 = AtomicU64::new(RequestLimits::DEFAULT_TIMEOUT_SECONDS);
/// [`RequestLimits::max_wait`] in force, in seconds.
static MAX_WAIT_SECONDS: AtomicU64 = AtomicU64::new(RequestLimits::DEFAULT_MAX_WAIT_SECONDS);
/// [`RequestLimits::download_max_bytes`] in force, in MiB.
static DOWNLOAD_MAX_MB: AtomicU32 = AtomicU32::new(RequestLimits::DEFAULT_DOWNLOAD_MAX_MB);

/// Sets the limits every limiter in the process applies from its next
/// request on, limiters made earlier included (the image limiters live for
/// the whole process). The server calls it once per lifetime, before any
/// provider request, with its configuration's values.
pub fn set_request_limits(limits: RequestLimits) {
    TIMEOUT_SECONDS.store(limits.timeout.as_secs(), Ordering::Relaxed);
    MAX_WAIT_SECONDS.store(limits.max_wait.as_secs(), Ordering::Relaxed);
    DOWNLOAD_MAX_MB.store(
        u32::try_from(limits.download_max_bytes / MIB).unwrap_or(u32::MAX),
        Ordering::Relaxed,
    );
}

/// The limits in force: the last [`set_request_limits`], else the defaults.
#[must_use]
pub fn request_limits() -> RequestLimits {
    RequestLimits::from_settings(
        TIMEOUT_SECONDS.load(Ordering::Relaxed),
        MAX_WAIT_SECONDS.load(Ordering::Relaxed),
        DOWNLOAD_MAX_MB.load(Ordering::Relaxed),
    )
}

// Only allow known non-secret identifiers. Some providers put API keys or
// signed tokens in URL paths, so never log arbitrary paths or whole queries.
fn request_context(provider: &str, url: &reqwest::Url) -> String {
    match provider {
        "musicbrainz" => url.path().to_owned(),
        "omdb" => url
            .query_pairs()
            .find(|(key, _)| key == "i")
            .map_or_else(|| "search".to_owned(), |(_, id)| id.into_owned()),
        _ => "lookup".to_owned(),
    }
}

/// A shared gate for metadata GETs, including retries and server cooldowns.
///
/// Honors `Retry-After` and exhausted `X-RateLimit-Remaining`/epoch
/// `X-RateLimit-Reset` headers. Transient failures (408, 429, 500, 502, 503,
/// 504 and request errors) receive at most four GET attempts with exponential
/// backoff and jitter. Connection failures open the circuit after one attempt.
/// State persists between calls, including after cancellation.
/// This coordinates callers within one process, not other clients sharing its IP.
///
/// Every logical request (retries excluded) is counted on
/// `ferrofin_metadata_provider_requests_total` under the limiter's bounded
/// `provider` label ([`crate::metrics`]).
#[derive(Debug, Clone)]
pub struct RateLimiter {
    provider: Arc<str>,
    /// The `provider` label of this limiter's request metrics.
    metric_label: &'static str,
    state: Arc<Mutex<RequestRate>>,
}

impl RateLimiter {
    /// Creates an independent quota gate. Clone it to share cooldowns.
    #[must_use]
    pub fn new(provider: impl Into<Arc<str>>) -> Self {
        let provider = provider.into();
        Self {
            metric_label: crate::metrics::provider_label(&provider),
            provider,
            state: Arc::default(),
        }
    }

    /// This gate — the same pacing, quota and cooldown state, shared with
    /// every other clone — with its requests counted under the provider
    /// `label` (bounded like every label: an unknown one is `other`). The
    /// label only names the caller in the metrics; it never splits the gate.
    #[must_use]
    pub(crate) fn counted_as(&self, label: &str) -> Self {
        Self {
            metric_label: crate::metrics::provider_label(label),
            ..self.clone()
        }
    }

    /// A fresh gate (sharing nothing with `self`) that skips failure backoff and
    /// its jitter, for a test of what an endpoint does when its provider fails.
    /// Unlike [`test_support::skip_backoff`] it reaches this limiter only, so
    /// the limiter's own tests still see real backoff. Every retry is still sent.
    #[cfg(test)]
    pub(crate) fn without_backoff(self) -> Self {
        let rate = RequestRate {
            skip_backoff: true,
            ..RequestRate::default()
        };
        Self {
            state: Arc::new(Mutex::new(rate)),
            ..self
        }
    }

    /// Whether `other` is a clone of this gate (shares its state).
    #[cfg(test)]
    pub(crate) fn shares_gate_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    /// The `provider` label its requests are counted under.
    #[cfg(test)]
    pub(crate) fn metric_label(&self) -> &'static str {
        self.metric_label
    }

    /// Executes a GET with the caller's minimum interval and bounded retries.
    ///
    /// Returns `None` for permanent errors, exhausted retries,
    /// non-GET/non-replayable requests, an open circuit, or a pending cooldown
    /// longer than the maximum wait ([`request_limits`]). Long cooldowns are retained for later calls. Each HTTP
    /// attempt has the default timeout ([`request_limits`]); explicit request timeouts are preserved.
    /// The shared gate covers response headers as well as
    /// dispatch, so concurrent callers cannot miss a newly received cooldown.
    /// Cooldowns survive exhausted retries and cancelled callers.
    pub async fn send_get(
        &self,
        request: reqwest::RequestBuilder,
        interval: Duration,
    ) -> Option<reqwest::Response> {
        let (http, request) = request.build_split();
        let request = request.ok()?;
        if request.method() != reqwest::Method::GET {
            return None;
        }
        self.execute_observed(http, request, interval, GET_ATTEMPTS)
            .await
            .ok()
            .filter(|response| response.status().is_success())
    }

    /// Send a provider request. GETs receive bounded retries; other methods are
    /// dispatched only once, but still observe and respect the shared cooldown.
    /// HTTP errors are returned intact so callers can interpret API responses.
    ///
    /// # Errors
    /// Returns an error for transport/build failures, a non-replayable GET, or
    /// an open circuit, or a cooldown longer than the configured maximum wait.
    pub async fn send_request(
        &self,
        request: reqwest::RequestBuilder,
        interval: Duration,
    ) -> Result<reqwest::Response, RequestError> {
        let (http, request) = request.build_split();
        let request = request.map_err(|error| RequestError::Http(error.without_url()))?;
        self.execute_observed(http, request, interval, GET_ATTEMPTS)
            .await
    }

    /// [`send_request`](Self::send_request) that is never sent again, even a
    /// GET, so the caller gets the first answer, whatever its status. For a
    /// server that counts what it refused against its user.
    pub(crate) async fn send_once(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, RequestError> {
        let (http, request) = request.build_split();
        let request = request.map_err(|error| RequestError::Http(error.without_url()))?;
        self.execute_observed(http, request, Duration::ZERO, 1)
            .await
    }

    /// [`execute`](Self::execute), counting a failed outcome into the
    /// caller's [`count_request_failures`] scope and the request into the
    /// provider request metrics.
    async fn execute_observed(
        &self,
        http: reqwest::Client,
        request: reqwest::Request,
        interval: Duration,
        get_attempts: u32,
    ) -> Result<reqwest::Response, RequestError> {
        let mut sent = 0;
        let result = self
            .execute(http, request, interval, get_attempts, &mut sent)
            .await;
        crate::metrics::request_finished(self.metric_label, request_result(&result, sent));
        let failed = match &result {
            Err(_) => true,
            Ok(response) => {
                is_failure_status(response.status()) && !is_redirect_to_follow(response)
            }
        };
        if failed {
            note_request_failure();
        }
        result
    }

    /// Sends `request` with its retries (a GET up to `get_attempts` times);
    /// `sent` counts the attempts that actually went out.
    async fn execute(
        &self,
        http: reqwest::Client,
        request: reqwest::Request,
        interval: Duration,
        get_attempts: u32,
        sent: &mut u32,
    ) -> Result<reqwest::Response, RequestError> {
        let attempts = if request.method() == reqwest::Method::GET {
            get_attempts
        } else {
            1
        };
        let context = request_context(&self.provider, request.url());
        // One line per outbound provider call (retries excluded): what counts a
        // scan's remote traffic. Debug, because it scales with library size.
        tracing::debug!(provider = %self.provider, item_id = request_item(), %context, "metadata provider request");
        let mut original = Some(request);
        let interval = interval.min(Duration::from_secs(u64::from(u32::MAX)));
        let limits = request_limits();
        for attempt in 1..=attempts {
            let mut rate = self.state.lock().await;
            // ponytail: serialize through response headers so quota updates cannot
            // race. This limits each provider/origin to one request in flight;
            // revisit with quota reservations if scans become concurrent.
            rate.wait_ready(&self.provider, &context, limits.max_wait)
                .await?;
            // Reserve before awaiting I/O, including when this future is cancelled.
            rate.consume_quota();
            rate.next = Some(Instant::now() + interval.max(rate.adaptive_interval()));
            let mut attempt_request = if attempts == 1 {
                original.take().ok_or(RequestError::NotReplayable)?
            } else {
                original
                    .as_ref()
                    .and_then(reqwest::Request::try_clone)
                    .ok_or(RequestError::NotReplayable)?
            };
            attempt_request.timeout_mut().get_or_insert(limits.timeout);
            if *sent > 0 {
                crate::metrics::retried(self.metric_label);
            }
            *sent += 1;
            let response = http.execute(attempt_request).await;
            match response {
                Ok(resp) => {
                    let status = resp.status();
                    let retryable = self.observe_response(&mut rate, &resp, &context, interval);
                    if status.is_success() || attempt == attempts {
                        return Ok(resp);
                    }
                    if !retryable {
                        return Ok(resp);
                    }
                }
                Err(error) => {
                    let error = error.without_url();
                    if !error.is_timeout() && !error.is_connect() && !error.is_request() {
                        // A refused redirect names its reason only in its source.
                        let cause =
                            std::error::Error::source(&error).map_or_default(ToString::to_string);
                        tracing::warn!(provider = %self.provider, item_id = request_item(), %context, %error, %cause, "Metadata provider request failed");
                        return Err(RequestError::Http(error.without_url()));
                    }
                    rate.failed(Duration::ZERO);
                    if rate.failures == 1 {
                        tracing::warn!(
                            provider = %self.provider, item_id = request_item(), %context, %error,
                            "Metadata provider connection failed; entering backoff"
                        );
                    }
                    tracing::debug!(
                        provider = %self.provider,
                        item_id = request_item(),
                        attempt,
                        "Metadata provider request failed; backing off"
                    );
                    if error.is_connect() {
                        // One failed connection attempt is enough. Subsequent
                        // lookups skip immediately until the next probe deadline.
                        rate.open_until = rate.next;
                        return Err(RequestError::Http(error.without_url()));
                    }
                    if attempt == attempts {
                        return Err(RequestError::Http(error.without_url()));
                    }
                }
            }
        }
        Err(RequestError::NotReplayable)
    }
    fn observe_response(
        &self,
        rate: &mut RequestRate,
        response: &reqwest::Response,
        context: &str,
        interval: Duration,
    ) -> bool {
        let status = response.status();
        let headers = response.headers();
        let retryable = matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504);
        rate.observe_quota(headers, chrono::Utc::now());
        let server_delay = server_delay(headers, chrono::Utc::now()).max(rate.quota_delay());
        if retryable {
            let delay = rate.failed(server_delay);
            if rate.failures == 1 {
                tracing::warn!(provider = %self.provider, item_id = request_item(), %context, %status,
                    rate_limit_zone = ?headers.get("x-ratelimit-zone"),
                    remaining = ?headers.get("x-ratelimit-remaining"),
                    reset = ?headers.get("x-ratelimit-reset"),
                    retry_after = ?headers.get("retry-after"),
                    "Metadata provider unavailable; entering backoff");
            }
            tracing::debug!(provider = %self.provider, item_id = request_item(), %context, %status,
                delay_ms = delay.as_millis(), "Metadata provider request rejected; backing off");
        } else {
            if status == reqwest::StatusCode::NOT_FOUND {
                // Provider clients and request metrics already classify 404
                // as an empty result, not an authentication or service failure.
                tracing::debug!(provider = %self.provider, item_id = request_item(), %context, %status,
                    "Metadata provider lookup returned no result");
            } else if !status.is_success() && !is_redirect_to_follow(response) {
                tracing::warn!(provider = %self.provider, item_id = request_item(), %context, %status,
                    "Metadata provider request rejected");
            } else if status.is_success() && rate.succeeded() {
                tracing::info!(provider = %self.provider, "Metadata provider requests recovered");
            }
            rate.postpone(interval.max(server_delay).max(rate.adaptive_interval()));
        }
        retryable
    }

    /// Executes a paced GET and decodes its successful response as JSON.
    /// Parse failures return `None`; transport retries are handled by [`Self::send_get`].
    pub async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        interval: Duration,
    ) -> Option<T> {
        self.get_json_cached(request, interval, None).await
    }

    /// [`Self::get_json`] with the answer kept on disk, as Jellyfin's OMDb and
    /// TheAudioDB providers keep theirs: `cache` names the answer's file and
    /// how long after it was written the file is used instead of a request.
    /// Every answer that parses is kept, a "not found" one included. A file
    /// that does not parse is asked for again.
    pub(crate) async fn get_json_cached<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        interval: Duration,
        cache: Option<(&Path, Duration)>,
    ) -> Option<T> {
        if let Some((path, max_age)) = cache
            && let Some(body) = fresh_cache_file(path, max_age).await
            && let Ok(answer) = serde_json::from_slice(&body)
        {
            return Some(answer);
        }
        let response = self.send_get(request, interval).await?;
        let context = request_context(&self.provider, response.url());
        let body = response.counted_bytes().await;
        match body.and_then(|body| Ok((counted_decode(&body)?, body))) {
            Ok((answer, body)) => {
                if let Some((path, _)) = cache {
                    self.write_cache_file(path, &body).await;
                }
                Some(answer)
            }
            // As an image past the limit is: at debug, since a library may
            // hold any number of them.
            Err(BodyError::TooLarge) => {
                tracing::debug!(provider = %self.provider, item_id = request_item(), %context, "Metadata provider response is over the download limit");
                None
            }
            Err(error) => {
                tracing::warn!(provider = %self.provider, item_id = request_item(), %context, %error, "Metadata provider response could not be parsed");
                None
            }
        }
    }

    /// Writes an answer to its cache file. Best-effort: a failed write only
    /// means the next lookup asks the provider again.
    async fn write_cache_file(&self, path: &Path, body: &[u8]) {
        if let Some(dir) = path.parent() {
            let _ = tokio::fs::create_dir_all(dir).await;
        }
        if let Err(error) = tokio::fs::write(path, body).await {
            tracing::debug!(provider = %self.provider, item_id = request_item(), %error, path = %path.display(), "Metadata provider response not cached");
        }
    }
}

/// The cache file at `path` while it was written within `max_age` (a write
/// time in the future counts as fresh, as C#'s negative age does).
async fn fresh_cache_file(path: &Path, max_age: Duration) -> Option<Vec<u8>> {
    let written = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    let age = SystemTime::now()
        .duration_since(written)
        .unwrap_or_default();
    if age > max_age {
        return None;
    }
    tokio::fs::read(path).await.ok()
}

/// The `result` label of one logical request ([`crate::metrics`]): `skipped`
/// only when nothing was ever sent (an open circuit or a cooldown longer than
/// the caller may wait). A request that went out and then gave up — say a
/// 429 whose `Retry-After` outlasts the wait for the retry — `failed`. A
/// redirect handed back to be followed ([`is_redirect_to_follow`]) is `ok`:
/// each hop an image download follows is a request of its own.
pub(crate) fn request_result(
    result: &Result<reqwest::Response, RequestError>,
    sent: u32,
) -> crate::metrics::RequestResult {
    use crate::metrics::RequestResult;
    match result {
        Err(RequestError::Cooldown) if sent == 0 => RequestResult::Skipped,
        Ok(response) if response.status().is_success() || is_redirect_to_follow(response) => {
            RequestResult::Ok
        }
        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
            RequestResult::NotFound
        }
        Ok(_) | Err(_) => RequestResult::Failed,
    }
}

tokio::task_local! {
    /// The failed provider requests of the [`count_request_failures`] scope
    /// the current task is running in, if any.
    static REQUEST_FAILURES: std::cell::Cell<u32>;
    /// The item of the [`for_item`] scope the current task is running in,
    /// if any.
    static REQUEST_ITEM: uuid::Uuid;
}

/// Runs `future` as provider work for the item `item_id`: every per-request
/// line and request failure a [`RateLimiter`] logs inside it carries
/// `item_id` (its streak summaries, "recovered" and "cooldown ended", do
/// not), and so do the provider failures counted beside the limiter (an
/// artwork response that is no image, a download that could not be sent, an
/// `OMDb` body or a studio manifest that does not read). The limiter's
/// events name only the provider and a redacted context, so without it a
/// warning cannot say which item's refresh failed (upstream's
/// `Error in {Provider} for {Item}`). A field, not a span: a
/// span per refreshed item would put one span per item into a scan's trace.
/// Like [`count_request_failures`], it does not reach a task
/// `tokio::spawn`ed inside `future`. Not an async function, which would
/// hold `future` twice.
pub fn for_item<F: std::future::Future>(
    item_id: uuid::Uuid,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    REQUEST_ITEM.scope(item_id, future)
}

/// The item of the enclosing [`for_item`] scope, as a log field: recorded as
/// `item_id`, and left out outside a scope.
pub(crate) fn request_item() -> Option<tracing::field::DisplayValue<uuid::Uuid>> {
    REQUEST_ITEM
        .try_with(|id| tracing::field::display(*id))
        .ok()
}

/// Whether a final response status means the provider failed, rather than
/// answered. A 404 is an answer ("nothing here"): the provider clients
/// report it as a miss, the way `TMDbLib` returns `null` for it instead of
/// throwing. Every other non-success status (a 5xx or 429 that outlived
/// its retries, an auth failure, a rejected request) is a failure. A redirect
/// handed back to be followed ([`is_redirect_to_follow`]) is not a final
/// response, and its caller leaves it out.
pub(crate) fn is_failure_status(status: reqwest::StatusCode) -> bool {
    !status.is_success() && status != reqwest::StatusCode::NOT_FOUND
}

/// The statuses reqwest's own redirect policy follows.
pub(crate) const REDIRECT_STATUSES: [reqwest::StatusCode; 5] = [
    reqwest::StatusCode::MOVED_PERMANENTLY,
    reqwest::StatusCode::FOUND,
    reqwest::StatusCode::SEE_OTHER,
    reqwest::StatusCode::TEMPORARY_REDIRECT,
    reqwest::StatusCode::PERMANENT_REDIRECT,
];

/// Whether `response` is a redirect handed back for its caller to follow: one
/// of [`REDIRECT_STATUSES`], with a `Location`. A client that follows
/// redirects never hands one back, so only the image downloads, which follow
/// them themselves to vet each hop, see one: an answer, not a failure. Any
/// other 3xx is what it always was.
pub(crate) fn is_redirect_to_follow(response: &reqwest::Response) -> bool {
    REDIRECT_STATUSES.contains(&response.status())
        && response.headers().contains_key(reqwest::header::LOCATION)
}

/// Counts one failed provider call into the enclosing
/// [`count_request_failures`] scope. Outside any scope it does nothing.
///
/// Every request through a [`RateLimiter`] is counted already; a provider
/// that does not go through one (a sandboxed plugin, say) calls this when it
/// fails, so its failure is told apart from a miss the same way.
pub fn note_request_failure() {
    let _ = REQUEST_FAILURES.try_with(|failures| failures.set(failures.get().saturating_add(1)));
}

/// Runs `future` and returns its output together with how many provider
/// calls made while it ran **failed**:
///
/// - a request through a [`RateLimiter`] that ended in a transport error,
///   was skipped by an open circuit or a cooldown, or whose final status is
///   neither a success nor a 404 (a 404 is an answer: "nothing here");
/// - a response body that could not be read or decoded (every provider
///   client in this crate reads bodies through a counting reader);
/// - anything that called [`note_request_failure`] (a provider outside this
///   crate, such as a sandboxed plugin, or a cached failure being re-read).
///
/// This is what tells a provider that *errored* from one that *found
/// nothing* — the provider clients collapse both into `None` — so a caller
/// can apply upstream's rule that a refresh with a provider failure is not
/// recorded as complete (`MetadataService.RefreshMetadata` stamps
/// `DateLastRefreshed` only when `RefreshResult.Failures == 0`). Requests
/// made from other tasks (anything `tokio::spawn`ed inside `future`) are not
/// counted: a task-local does not cross a spawn.
pub async fn count_request_failures<F: std::future::Future>(future: F) -> (F::Output, u32) {
    REQUEST_FAILURES
        .scope(std::cell::Cell::new(0), async move {
            let output = future.await;
            (output, REQUEST_FAILURES.with(std::cell::Cell::get))
        })
        .await
}

/// Body reads of a provider response that count a failed read or decode
/// into the enclosing [`count_request_failures`] scope — a truncated or
/// malformed `200` is a failure, not an answer. Every provider client in this
/// crate reads its bodies through these, under the download limit
/// ([`request_limits`]; gl-1095, gl-76). Past the limit is an answer, not a
/// failure: the next attempt would get the same body.
pub(crate) trait CountedBody: Sized {
    /// The body as JSON (`Response::json`), counting a read or decode error.
    async fn counted_json<T: serde::de::DeserializeOwned>(self) -> Result<T, BodyError>;
    /// The whole body, counting a read error.
    async fn counted_bytes(self) -> Result<Vec<u8>, BodyError>;
    /// The body as text (`Response::text`: UTF-8, a malformed sequence
    /// replaced), counting a read error.
    async fn counted_text(self) -> Result<String, BodyError>;
}

/// Counts `result`'s error, if any, and hands it back.
fn counted<T>(result: Result<T, reqwest::Error>) -> Result<T, reqwest::Error> {
    if result.is_err() {
        note_request_failure();
    }
    result
}

/// `body` as JSON, counting a decode error.
fn counted_decode<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, BodyError> {
    serde_json::from_slice(body).map_err(|error| {
        note_request_failure();
        BodyError::Decode(error)
    })
}

impl CountedBody for reqwest::Response {
    async fn counted_json<T: serde::de::DeserializeOwned>(self) -> Result<T, BodyError> {
        counted_decode(&self.counted_bytes().await?)
    }
    async fn counted_bytes(self) -> Result<Vec<u8>, BodyError> {
        CappedBody::new(self, request_limits().download_max_bytes)?
            .read_to_end(Vec::new())
            .await
    }
    async fn counted_text(self) -> Result<String, BodyError> {
        let body = self.counted_bytes().await?;
        Ok(String::from_utf8(body)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
    }
}

/// `response`'s whole body under the download limit in force
/// ([`request_limits`], `image_download_max_mb`), for a body from a host
/// someone else controls that is read outside this crate: a remote subtitle
/// (gl-1708). It is the read every provider body goes through, so a read
/// error also counts into an enclosing [`count_request_failures`] scope.
///
/// # Errors
///
/// [`BodyError::TooLarge`] once the body, decoded, passes the limit;
/// [`BodyError::Read`] when it cannot be read.
pub async fn read_capped(response: reqwest::Response) -> Result<Vec<u8>, BodyError> {
    response.counted_bytes().await
}

/// Why a capped body read stopped.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    /// The connection failed, or the request's timeout ran out.
    #[error("provider response could not be read: {0}")]
    Read(#[from] reqwest::Error),
    /// The body declared, or turned out to hold, more than the limit.
    #[error("provider response is over the download limit")]
    TooLarge,
    /// The body is not the JSON asked for.
    #[error("provider response could not be decoded: {0}")]
    Decode(serde_json::Error),
}

/// A response body read a chunk at a time under a byte limit, so nothing past
/// the limit is ever held. The running count is the enforcement:
/// `Content-Length` only lets a body that admits to being too large be refused
/// unread, since it is absent on a chunked response and need not be true.
pub(crate) struct CappedBody {
    response: reqwest::Response,
    limit: u64,
    read: u64,
}

impl CappedBody {
    /// `response`'s body, or [`BodyError::TooLarge`] when it declares more
    /// than `limit` bytes.
    pub(crate) fn new(response: reqwest::Response, limit: u64) -> Result<Self, BodyError> {
        if response
            .content_length()
            .is_some_and(|length| length > limit)
        {
            return Err(BodyError::TooLarge);
        }
        Ok(Self {
            response,
            limit,
            read: 0,
        })
    }

    /// Appends the next chunk to `buffer`; `false` when the body has ended.
    pub(crate) async fn read_into(&mut self, buffer: &mut Vec<u8>) -> Result<bool, BodyError> {
        let chunk = self
            .response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url);
        let Some(chunk) = counted(chunk)? else {
            return Ok(false);
        };
        self.read = self.read.saturating_add(chunk.len() as u64);
        if self.read > self.limit {
            return Err(BodyError::TooLarge);
        }
        buffer.extend_from_slice(&chunk);
        Ok(true)
    }

    /// The rest of the body, appended to `buffer`. It is sized from the
    /// declared length, if that can be had, so that it is not copied as it
    /// grows: a declared length is only a hint, and a failed allocation must
    /// not end the process for one.
    pub(crate) async fn read_to_end(mut self, mut buffer: Vec<u8>) -> Result<Vec<u8>, BodyError> {
        let declared = self.response.content_length().unwrap_or(0);
        let declared = usize::try_from(declared.min(self.limit)).unwrap_or(0);
        let _ = buffer.try_reserve_exact(declared);
        while self.read_into(&mut buffer).await? {}
        Ok(buffer)
    }
}

/// A request failed before a usable HTTP response was received.
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    /// Transport/build errors never expose request URLs containing credentials.
    #[error("provider HTTP request failed: {0}")]
    Http(#[source] reqwest::Error),
    /// Preserve long cooldowns without blocking the scan indefinitely.
    #[error("provider cooldown is active")]
    Cooldown,
    /// The request body cannot be duplicated for a safe retry.
    #[error("provider request cannot be replayed")]
    NotReplayable,
}

/// Apply a provider's quota without imposing a fixed request interval.
pub(crate) trait LimitedRequest {
    async fn send_limited(self, limiter: &RateLimiter) -> Result<reqwest::Response, RequestError>;
}

impl LimitedRequest for reqwest::RequestBuilder {
    async fn send_limited(self, limiter: &RateLimiter) -> Result<reqwest::Response, RequestError> {
        limiter.send_request(self, Duration::ZERO).await
    }
}

/// Pacing and cooldown state for one provider quota.
#[derive(Debug, Default)]
struct RequestRate {
    next: Option<Instant>,
    open_until: Option<Instant>,
    skipped: u64,
    failures: u32,
    successes: u32,
    last_failure: Option<Instant>,
    quota: Option<Quota>,
    /// Set by `RateLimiter::without_backoff`: this gate skips failure backoff.
    #[cfg(test)]
    skip_backoff: bool,
}

impl RequestRate {
    /// Whether failure backoff and jitter are off, for this gate or the process.
    #[cfg(test)]
    fn backoff_skipped(&self) -> bool {
        self.skip_backoff || backoff_skipped()
    }

    /// Whether failure backoff and jitter are off for the process.
    #[cfg(not(test))]
    #[expect(clippy::unused_self, reason = "same call shape as the test build")]
    fn backoff_skipped(&self) -> bool {
        backoff_skipped()
    }

    async fn wait_ready(
        &mut self,
        provider: &str,
        context: &str,
        max_wait: Duration,
    ) -> Result<(), RequestError> {
        self.postpone(self.quota_delay());
        let now = Instant::now();
        let open = self.open_until.is_some_and(|until| until > now);
        let long_wait = self
            .next
            .is_some_and(|next| next.saturating_duration_since(now) > max_wait);
        if open || long_wait {
            if self.skipped == 0 && self.failures == 0 {
                tracing::warn!(
                    provider,
                    item_id = request_item(),
                    context,
                    "Metadata provider quota cooldown active; skipping lookups"
                );
            }
            self.skipped = self.skipped.saturating_add(1);
            return Err(RequestError::Cooldown);
        }
        if let Some(next) = self.next {
            tokio::time::sleep_until(next).await;
        }
        self.open_until = None;
        if self.skipped > 0 {
            let skipped = std::mem::take(&mut self.skipped);
            tracing::info!(
                provider,
                skipped,
                "Metadata provider cooldown ended; resuming lookups"
            );
        }
        Ok(())
    }

    fn adaptive_interval(&self) -> Duration {
        if self.failures == 0 || self.backoff_skipped() {
            return Duration::ZERO;
        }
        Duration::from_secs(2_u64 << self.failures.min(6).saturating_sub(1)).min(BACKOFF_CAP)
    }

    // A single successful request does not prove a congested service recovered.
    // Require a healthy streak AND a quiet minute, then ease off one level.
    fn succeeded(&mut self) -> bool {
        self.successes = self.successes.saturating_add(1);
        if self.failures > 0
            && self.successes >= RECOVERY_SUCCESSES
            && self
                .last_failure
                .is_some_and(|last| last.elapsed() >= RECOVERY_QUIET)
        {
            self.failures -= 1;
            self.successes = 0;
            return self.failures == 0;
        }
        false
    }

    fn observe_quota(
        &mut self,
        headers: &reqwest::header::HeaderMap,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let remaining = header_number(headers, "x-ratelimit-remaining")
            .or_else(|| header_number(headers, "ratelimit-remaining"));
        let relative = header_number(headers, "x-ratelimit-reset-in")
            .or_else(|| header_number(headers, "ratelimit-reset"))
            .map(Duration::from_secs);
        let absolute = header_number(headers, "x-ratelimit-reset")
            .and_then(|v| i64::try_from(v).ok())
            .and_then(|v| chrono::DateTime::from_timestamp(v, 0))
            .and_then(|reset| (reset - server_now(headers, now)).to_std().ok());
        if let (Some(remaining), Some(window)) = (remaining, relative.or(absolute)) {
            // A second of slack covers integer header precision at the boundary.
            self.quota = Some(Quota {
                remaining,
                reset: Instant::now()
                    + window.min(Duration::from_secs(u64::from(u32::MAX)))
                    + Duration::from_secs(1),
            });
        }
    }

    fn quota_delay(&self) -> Duration {
        self.quota.as_ref().map_or(Duration::ZERO, |quota| {
            let window = quota.reset.saturating_duration_since(Instant::now());
            // Spread the remaining budget across the rest of the window rather
            // than bursting until Remaining reaches zero. No advertised budget
            // means no calls until reset, even if later responses omit headers.
            window / u32::try_from(quota.remaining.max(1)).unwrap_or(u32::MAX)
        })
    }

    fn consume_quota(&mut self) {
        if let Some(quota) = &mut self.quota {
            if quota.reset <= Instant::now() {
                self.quota = None;
            } else {
                quota.remaining = quota.remaining.saturating_sub(1);
            }
        }
    }

    fn postpone(&mut self, delay: Duration) {
        // Bound untrusted numeric headers to a representable monotonic deadline.
        let deadline = Instant::now() + delay.min(Duration::from_secs(u64::from(u32::MAX)));
        self.next = Some(self.next.map_or(deadline, |next| next.max(deadline)));
    }

    fn failed(&mut self, server_delay: Duration) -> Duration {
        self.failures = self.failures.saturating_add(1);
        self.successes = 0;
        self.last_failure = Some(Instant::now());
        let backoff = self.adaptive_interval();
        // Positive jitter avoids synchronizing clients without shortening Retry-After.
        let jitter = if self.backoff_skipped() {
            Duration::ZERO
        } else {
            Duration::from_millis(u64::from(uuid::Uuid::new_v4().as_bytes()[0]))
        };
        let delay = backoff.max(server_delay).saturating_add(jitter);
        self.postpone(delay);
        if self.failures >= OPEN_AFTER_FAILURES {
            self.open_until = self.next;
        }
        delay
    }
}

#[derive(Debug)]
struct Quota {
    remaining: u64,
    reset: Instant,
}

fn header_number(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.parse().ok()
}

fn server_now(
    headers: &reqwest::header::HeaderMap,
    fallback: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    headers
        .get("date")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| chrono::DateTime::parse_from_rfc2822(v).ok())
        .map_or(fallback, |date| date.with_timezone(&chrono::Utc))
}

/// Honor Retry-After (seconds or HTTP date), plus the epoch reset
/// when the advertised quota is exhausted. Date avoids client/server clock skew.
fn server_delay(
    headers: &reqwest::header::HeaderMap,
    now: chrono::DateTime<chrono::Utc>,
) -> Duration {
    let value = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let now = value("date")
        .and_then(|v| chrono::DateTime::parse_from_rfc2822(v).ok())
        .map_or(now, |date| date.with_timezone(&chrono::Utc));
    let until = |date: chrono::DateTime<chrono::Utc>| (date - now).to_std().unwrap_or_default();
    let retry = value("retry-after")
        .and_then(|v| {
            v.parse::<u64>().ok().map(Duration::from_secs).or_else(|| {
                chrono::DateTime::parse_from_rfc2822(v)
                    .ok()
                    .map(|date| until(date.with_timezone(&chrono::Utc)))
            })
        })
        .unwrap_or_default();
    let reset = if value("x-ratelimit-remaining").and_then(|v| v.parse::<u64>().ok()) == Some(0) {
        value("x-ratelimit-reset")
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(|v| chrono::DateTime::from_timestamp(v, 0))
            .map_or(Duration::ZERO, until)
    } else {
        Duration::ZERO
    };
    retry.max(reset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_capture::{LogBuffer, init_log_capture};
    /// `RequestRate::failed`'s jitter is one random byte of milliseconds.
    const MAX_JITTER: Duration = Duration::from_millis(u8::MAX as u64);
    // Real sockets need executor turns before a paused clock advances to an
    // HTTP timeout. Keep the runtime runnable and advance virtual milliseconds
    // explicitly, giving loopback I/O ample turns between ticks. No real sleeps.
    struct TestClock(tokio::task::JoinHandle<()>);
    impl TestClock {
        fn start() -> Self {
            Self(tokio::spawn(async {
                loop {
                    for _ in 0..100 {
                        tokio::task::yield_now().await;
                    }
                    tokio::time::advance(Duration::from_millis(1)).await;
                }
            }))
        }
    }
    impl Drop for TestClock {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    /// A body that stops arriving ends at the request's timeout, which is why
    /// image downloads need no deadline of their own. In virtual time: the
    /// timeout's floor is 10 s.
    #[tokio::test(start_paused = true)]
    async fn the_timeout_ends_a_body_that_stops_arriving() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_stalled(MockServer::raw_ok(
            "Content-Length: 1000\r\n",
            b"the start of the body",
        ))
        .await;
        let _clock = TestClock::start();
        let response = RateLimiter::new("stalled")
            .send_request(reqwest::Client::new().get(&server.base_url), Duration::ZERO)
            .await
            .expect("the headers came");

        let timeout = request_limits().timeout;
        let body = tokio::time::timeout(timeout * 2, response.counted_bytes());
        let error = body
            .await
            .expect("the request's timeout ended the read")
            .expect_err("the body never finished");

        assert!(
            matches!(&error, BodyError::Read(error) if error.is_timeout()),
            "{error:?}"
        );
    }

    async fn lookup(client: &RateLimiter, url: &str, name: &str) -> Option<String> {
        let response: serde_json::Value = client
            .get_json(
                reqwest::Client::new()
                    .get(format!("{url}/ws/2/artist"))
                    .query(&[("query", name)]),
                Duration::from_secs(1),
            )
            .await?;
        Some(response["artists"][0]["id"].as_str()?.to_owned())
    }

    /// Each limit is clamped to its range, and the defaults sit inside them.
    #[test]
    fn request_limits_are_clamped_to_their_ranges() {
        let secs = |limits: RequestLimits| {
            (
                limits.timeout.as_secs(),
                limits.max_wait.as_secs(),
                limits.download_max_bytes / MIB,
            )
        };
        assert_eq!(secs(RequestLimits::default()), (20, 60, 64));
        assert_eq!(
            secs(RequestLimits::from_settings(30, 120, 128)),
            (30, 120, 128)
        );
        assert_eq!(secs(RequestLimits::from_settings(1, 1, 1)), (10, 30, 16));
        assert_eq!(
            secs(RequestLimits::from_settings(u64::MAX, u64::MAX, u32::MAX)),
            (60, 300, 256)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn quota_budget_is_paced_and_retained_without_headers() {
        let mut rate = RequestRate::default();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("date", "Tue, 15 Sep 2026 17:04:50 GMT".parse().unwrap());
        headers.insert("x-ratelimit-remaining", "2".parse().unwrap());
        headers.insert("x-ratelimit-reset", "1789491900".parse().unwrap());
        rate.observe_quota(&headers, chrono::Utc::now());
        assert_eq!(rate.quota_delay(), Duration::from_millis(5500));
        tokio::time::advance(rate.quota_delay()).await;
        rate.consume_quota();
        rate.observe_quota(&reqwest::header::HeaderMap::new(), chrono::Utc::now());
        assert_eq!(rate.quota.as_ref().unwrap().remaining, 1);
        assert_eq!(rate.quota_delay(), Duration::from_millis(5500));
        rate.consume_quota();
        assert_eq!(rate.quota.as_ref().unwrap().remaining, 0);
        assert_eq!(rate.quota_delay(), Duration::from_millis(5500));
        tokio::time::advance(rate.quota_delay()).await;
        rate.consume_quota();
        assert!(rate.quota.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn intermittent_success_does_not_reset_congestion_penalty() {
        let mut rate = RequestRate::default();
        rate.failed(Duration::ZERO);
        assert!(!rate.succeeded());
        assert_eq!(rate.adaptive_interval(), Duration::from_secs(2));
        rate.failed(Duration::ZERO);
        assert!(!rate.succeeded());
        assert_eq!(rate.adaptive_interval(), Duration::from_secs(4));
        for _ in 0..10 {
            assert!(!rate.succeeded());
        }
        assert_eq!(
            rate.failures, 2,
            "success bursts cannot prematurely declare recovery"
        );
        tokio::time::advance(Duration::from_mins(1)).await;
        assert!(!rate.succeeded());
        assert_eq!(rate.failures, 1);
        for _ in 0..4 {
            assert!(!rate.succeeded());
        }
        assert!(rate.succeeded());
        assert_eq!(rate.adaptive_interval(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn successful_quota_exhaustion_holds_concurrent_callers_until_reset() {
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![
            (200, "Date: Tue, 15 Sep 2026 17:04:50 GMT\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 1789491891\r\n"),
            (200, ""),
        ]).await;
        let client = RateLimiter::new("quota-test");
        let (a, b) = tokio::join!(lookup(&client, &url, "a"), lookup(&client, &url, "b"));
        assert!(a.is_some() && b.is_some());
        let times = task.await.unwrap();
        assert!(times[1] - times[0] >= Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn headerless_success_has_no_fixed_pacing() {
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![(200, ""), (200, "")]).await;
        let limiter = RateLimiter::new("headerless");
        for _ in 0..2 {
            assert!(
                reqwest::Client::new()
                    .get(&url)
                    .send_limited(&limiter)
                    .await
                    .is_ok()
            );
            let state = limiter.state.lock().await;
            assert!(state.next.unwrap() <= Instant::now());
            assert!(state.quota.is_none());
            assert_eq!(state.adaptive_interval(), Duration::ZERO);
        }
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn post_is_not_retried_but_retains_server_cooldown() {
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![(429, "Retry-After: 120\r\n")]).await;
        let limiter = RateLimiter::new("post-test");
        let http = reqwest::Client::new();
        let response = limiter
            .send_request(http.post(&url).body("payload"), Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(response.status(), 429);
        assert_eq!(task.await.unwrap().len(), 1);
        assert!(matches!(
            limiter.send_request(http.get(&url), Duration::ZERO).await,
            Err(RequestError::Cooldown)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn relative_quota_headers_and_invalid_values() {
        for (remaining, reset) in [
            ("x-ratelimit-remaining", "x-ratelimit-reset-in"),
            ("ratelimit-remaining", "ratelimit-reset"),
        ] {
            let mut rate = RequestRate::default();
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(remaining, "2".parse().unwrap());
            headers.insert(reset, "9".parse().unwrap());
            rate.observe_quota(&headers, chrono::Utc::now());
            assert_eq!(rate.quota_delay(), Duration::from_secs(5));
            headers.insert(reset, "invalid".parse().unwrap());
            rate.observe_quota(&headers, chrono::Utc::now());
            assert_eq!(rate.quota_delay(), Duration::from_secs(5));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn connection_failure_opens_immediately_and_allows_later_probe() {
        let _clock = TestClock::start();
        // Bound for the whole test and never listening, so connecting is
        // refused. A port bound then dropped is free for another test
        // process's listener, whose answers this request would then read
        // (and whose script it would eat). The hold is exclusive only while
        // this socket does not set SO_REUSEADDR, as the assert checks.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        assert!(std::net::TcpListener::bind(addr).is_err(), "port is held");
        let url = format!("http://{addr}");
        let limiter = RateLimiter::new("offline");
        let http = reqwest::Client::new();
        assert!(
            matches!(limiter.send_request(http.get(&url), Duration::ZERO).await,
            Err(RequestError::Http(error)) if error.is_connect())
        );
        assert_eq!(limiter.state.lock().await.failures, 1);
        for _ in 0..3 {
            assert!(matches!(
                limiter.send_request(http.get(&url), Duration::ZERO).await,
                Err(RequestError::Cooldown)
            ));
        }
        assert_eq!(limiter.state.lock().await.skipped, 3);
        let (healthy, server) = scripted_server(vec![(200, "")]).await;
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(
            limiter
                .send_request(http.get(healthy), Duration::ZERO)
                .await
                .is_ok()
        );
        assert_eq!(limiter.state.lock().await.skipped, 0);
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn circuit_is_explicit_even_when_wait_threshold_exceeds_backoff() {
        let mut rate = RequestRate::default();
        for _ in 0..OPEN_AFTER_FAILURES {
            rate.failed(Duration::ZERO);
        }
        assert!(rate.open_until.is_some());
        // Remove jitter entirely: opening must not depend on it or max_wait.
        rate.next = Some(Instant::now() + BACKOFF_CAP);
        rate.open_until = rate.next;
        assert!(matches!(
            rate.wait_ready("test", "lookup", Duration::from_mins(5))
                .await,
            Err(RequestError::Cooldown)
        ));
        tokio::time::advance(BACKOFF_CAP).await;
        assert!(
            rate.wait_ready("test", "lookup", Duration::from_mins(5))
                .await
                .is_ok()
        );
        assert!(rate.open_until.is_none());
        assert_eq!(rate.skipped, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn warnings_identify_failures_and_cooldown_summary_counts_skips() {
        use tracing::instrument::WithSubscriber as _;
        init_log_capture();
        let _clock = TestClock::start();
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(logs.clone())
            .finish();
        async {
            let (url, server) = scripted_server(vec![(401, ""), (200, ""), (200, "")]).await;
            let client = RateLimiter::new("omdb");
            let http = reqwest::Client::new();
            let request = || {
                http.get(&url)
                    .query(&[("i", "tt123"), ("apikey", "private-key")])
            };
            assert!(client.send_get(request(), Duration::ZERO).await.is_none());
            assert!(
                client
                    .get_json::<u64>(request(), Duration::ZERO)
                    .await
                    .is_none()
            );
            client.state.lock().await.postpone(Duration::from_mins(2));
            for _ in 0..2 {
                assert!(client.send_get(request(), Duration::ZERO).await.is_none());
            }
            tokio::time::advance(Duration::from_mins(2)).await;
            assert!(client.send_get(request(), Duration::ZERO).await.is_some());
            server.await.unwrap();
        }
        .with_subscriber(subscriber)
        .await;
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.lines().any(|line| line.contains("WARN")
                && line.contains("tt123")
                && line.contains("401")),
            "missing rejection warning:\n{logs}"
        );
        assert!(
            logs.lines().any(|line| line.contains("WARN")
                && line.contains("tt123")
                && line.contains("could not be parsed")),
            "missing parse warning:\n{logs}"
        );
        assert!(
            logs.contains("skipped=2"),
            "missing cooldown summary:\n{logs}"
        );
        assert!(!logs.contains("private-key"));
    }

    /// A request's warnings name the item of the [`for_item`] scope it runs
    /// in, and only then (gl-1880): a streak's first failure, a rejection and
    /// an unreadable body alike.
    #[tokio::test(start_paused = true)]
    async fn warnings_inside_an_item_scope_name_the_item() {
        use tracing::instrument::WithSubscriber as _;
        init_log_capture();
        let _clock = TestClock::start();
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(logs.clone())
            .finish();
        let item = uuid::Uuid::from_u128(0x1880);
        async {
            let mut script = vec![(503, ""); GET_ATTEMPTS as usize];
            script.extend([(401, ""), (401, ""), (200, "")]);
            let (url, server) = scripted_server(script).await;
            let http = reqwest::Client::new();
            let unavailable = RateLimiter::new("tmdb").without_backoff();
            let rejected = RateLimiter::new("fanart");
            for_item(item, async {
                assert!(
                    unavailable
                        .send_get(http.get(&url), Duration::ZERO)
                        .await
                        .is_none()
                );
                assert!(
                    rejected
                        .send_get(http.get(&url), Duration::ZERO)
                        .await
                        .is_none()
                );
            })
            .await;
            assert!(
                rejected
                    .send_get(http.get(&url), Duration::ZERO)
                    .await
                    .is_none()
            );
            let unparsable = RateLimiter::new("omdb");
            let parsed = for_item(
                item,
                unparsable.get_json::<u64>(http.get(&url), Duration::ZERO),
            );
            assert!(parsed.await.is_none());
            server.await.unwrap();
        }
        .with_subscriber(subscriber)
        .await;
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        let named = format!("item_id={item}");
        for warning in ["unavailable; entering backoff", "could not be parsed"] {
            assert!(
                logs.lines()
                    .any(|line| line.contains(warning) && line.contains(&named)),
                "{warning}:\n{logs}"
            );
        }
        let rejections: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("request rejected"))
            .map(|line| line.contains(&named))
            .collect();
        assert_eq!(rejections, [true, false], "{logs}");
    }

    #[tokio::test(start_paused = true)]
    async fn missing_provider_entries_are_debug_but_access_rejections_warn() {
        use tracing::instrument::WithSubscriber as _;
        init_log_capture();
        let _clock = TestClock::start();
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.clone())
            .finish();
        async {
            let (url, server) = scripted_server(vec![(404, ""), (401, ""), (403, "")]).await;
            let limiter = RateLimiter::new("fanart");
            let http = reqwest::Client::new();
            for status in [404, 401, 403] {
                let response = limiter
                    .send_request(http.get(&url), Duration::ZERO)
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), status);
            }
            server.await.unwrap();
        }
        .with_subscriber(subscriber)
        .await;
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.lines().any(|line| line.contains("DEBUG")
                && line.contains("404")
                && line.contains("lookup returned no result")),
            "missing lookup debug event:\n{logs}"
        );
        assert!(
            !logs
                .lines()
                .any(|line| line.contains("WARN") && line.contains("404")),
            "lookup incorrectly warned:\n{logs}"
        );
        for status in ["401", "403"] {
            assert!(
                logs.lines().any(|line| line.contains("WARN")
                    && line.contains(status)
                    && line.contains("request rejected")),
                "missing {status} rejection warning:\n{logs}"
            );
        }
    }

    // The limits' bounds: `request_limits_are_clamped_to_their_ranges`; their
    // parsing is the server configuration's (`ferrofin-server`'s config tests).
    #[test]
    fn safe_request_identifiers() {
        let url =
            reqwest::Url::parse("https://example.org/private-key?apikey=secret&i=tt123").unwrap();
        assert_eq!(request_context("omdb", &url), "tt123");
        assert_eq!(request_context("audiodb", &url), "lookup");
        let url =
            reqwest::Url::parse("https://musicbrainz.org/ws/2/release/id?query=private").unwrap();
        assert_eq!(request_context("musicbrainz", &url), "/ws/2/release/id");
    }

    #[test]
    fn cooldown_headers_and_backoff() {
        use reqwest::header::HeaderMap;
        let now = chrono::DateTime::from_timestamp(1_789_491_890, 0).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "0".parse().unwrap());
        let mut rate = RequestRate::default();
        assert!(rate.failed(server_delay(&headers, now)) >= Duration::from_secs(2));
        assert!(rate.failed(Duration::ZERO) >= Duration::from_secs(4));
        for _ in 0..20 {
            rate.failed(Duration::ZERO);
        }
        let capped = rate.failed(Duration::ZERO);
        assert!(
            (BACKOFF_CAP..=BACKOFF_CAP + MAX_JITTER).contains(&capped),
            "backoff grows to the cap and stops there: {capped:?}"
        );
        headers.insert("retry-after", "120".parse().unwrap());
        assert_eq!(server_delay(&headers, now), Duration::from_mins(2));
        headers.insert(
            "retry-after",
            "Tue, 15 Sep 2026 17:05:00 GMT".parse().unwrap(),
        );
        headers.insert("date", "Tue, 15 Sep 2026 17:04:50 GMT".parse().unwrap());
        assert_eq!(server_delay(&headers, now), Duration::from_secs(10));
        headers.insert("retry-after", "invalid".parse().unwrap());
        headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
        headers.insert("x-ratelimit-reset", "1789491900".parse().unwrap());
        assert_eq!(server_delay(&headers, now), Duration::from_secs(10));
        headers.insert("x-ratelimit-remaining", "14".parse().unwrap());
        assert_eq!(server_delay(&headers, now), Duration::ZERO);
    }

    /// Jitter is under 256 ms and only ever lengthens a delay: it never
    /// shortens the backoff or a `Retry-After`.
    #[test]
    fn jitter_only_lengthens_the_delay() {
        let backoff = Duration::from_secs(2);
        let delays: Vec<_> = Vec::from_fn(32, |_| RequestRate::default().failed(Duration::ZERO));
        assert!(
            delays
                .iter()
                .all(|d| (backoff..=backoff + MAX_JITTER).contains(d)),
            "{delays:?}"
        );
        assert!(delays.iter().any(|d| *d > backoff), "no jitter: {delays:?}");
        let retry_after = Duration::from_mins(2);
        assert!(RequestRate::default().failed(retry_after) >= retry_after);
    }

    /// `without_backoff` drops backoff and jitter for one gate only; a server
    /// cooldown still applies, and a default gate keeps its real backoff.
    #[test]
    fn without_backoff_is_per_gate() {
        let skipping = RateLimiter::new("skipping").without_backoff();
        let mut rate = skipping.state.try_lock().expect("fresh gate");
        assert_eq!(rate.failed(Duration::ZERO), Duration::ZERO);
        let retry_after = Duration::from_secs(5);
        assert_eq!(rate.failed(retry_after), retry_after);
        drop(rate);

        let default = RateLimiter::new("default");
        let mut rate = default.state.try_lock().expect("fresh gate");
        assert!(rate.failed(Duration::ZERO) >= Duration::from_secs(2));
    }

    // Real HTTP exercises the entire request/retry path, including headers and
    // concurrent calls, without sending test traffic to MusicBrainz.
    async fn scripted_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<Instant>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut times = Vec::new();
            for (status, headers) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buf = [0; 1024];
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                times.push(Instant::now());
                let body = r#"{"artists":[{"id":"found"}]}"#;
                let response = format!(
                    "HTTP/1.1 {status} Test\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            times
        });
        (url, task)
    }

    #[tokio::test(start_paused = true)]
    async fn request_failures_are_counted_but_a_404_is_an_answer() {
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![(200, ""), (404, ""), (401, ""), (400, "")]).await;
        let client = RateLimiter::new("counted");
        let http = reqwest::Client::new();
        let (statuses, failures) = count_request_failures(async {
            let mut statuses = Vec::new();
            for _ in 0..4 {
                let response = client
                    .send_request(http.get(&url), Duration::ZERO)
                    .await
                    .unwrap();
                statuses.push(response.status().as_u16());
            }
            statuses
        })
        .await;
        assert_eq!(statuses, vec![200, 404, 401, 400]);
        assert_eq!(failures, 2, "401 and 400 failed; 200 and 404 answered");
        assert_eq!(task.await.unwrap().len(), 4);
    }

    /// A redirect handed back to be followed (the image downloads' client
    /// follows none itself) is an answer, counted `ok`; a 3xx that cannot be
    /// followed is still a failure.
    #[tokio::test]
    async fn a_redirect_to_follow_is_an_answer_and_another_3xx_a_failure() {
        use crate::mock_http::MockServer;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let client = RateLimiter::new("redirects");
        for (raw, status, answered) in [
            (
                b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n".to_vec(),
                302,
                true,
            ),
            (MockServer::raw_status("302 Found"), 302, false),
            (MockServer::raw_status("300 Multiple Choices"), 300, false),
        ] {
            let server = MockServer::start_raw(vec![raw]).await;
            let (response, failures) = count_request_failures(
                client.send_request(http.get(&server.base_url), Duration::ZERO),
            )
            .await;
            let response = response.unwrap();
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                failures,
                u32::from(!answered),
                "{status}, Location: {answered}"
            );
            let expected = if answered {
                crate::metrics::RequestResult::Ok
            } else {
                crate::metrics::RequestResult::Failed
            };
            assert_eq!(request_result(&Ok(response), 1), expected);
        }
    }

    /// gl-76: a JSON or text body is read under the download limit, as one
    /// read as bytes is (gl-1095). One that declares more is refused unread,
    /// and that is an answer, not a failure.
    #[tokio::test]
    async fn a_json_or_text_body_past_the_limit_is_refused() {
        use crate::mock_http::MockServer;
        let over = request_limits().download_max_bytes + 1;
        let server = MockServer::start_raw(vec![MockServer::raw_ok(
            &format!("Content-Length: {over}\r\n"),
            b"",
        )])
        .await;
        let http = reqwest::Client::new();
        let get = || async { http.get(&server.base_url).send().await.expect("headers") };

        let ((json, text), failures) = count_request_failures(async {
            let json = get().await.counted_json::<serde_json::Value>().await;
            (json, get().await.counted_text().await)
        })
        .await;

        assert!(matches!(json, Err(BodyError::TooLarge)), "{json:?}");
        assert!(matches!(text, Err(BodyError::TooLarge)), "{text:?}");
        assert_eq!(failures, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn skipped_and_undecodable_requests_count_as_failures() {
        let _clock = TestClock::start();
        let blocked = RateLimiter::new("blocked");
        blocked.state.lock().await.postpone(Duration::from_mins(2));
        let http = reqwest::Client::new();
        let ((), skipped) = count_request_failures(async {
            assert!(
                blocked
                    .send_get(http.get("http://127.0.0.1:9/"), Duration::ZERO)
                    .await
                    .is_none()
            );
        })
        .await;
        assert_eq!(skipped, 1, "a cooldown skip is a failure, not a miss");

        let (url, task) = scripted_server(vec![(200, "")]).await;
        let client = RateLimiter::new("decode");
        let (value, failures) =
            count_request_failures(client.get_json::<Vec<u8>>(http.get(&url), Duration::ZERO))
                .await;
        assert!(value.is_none());
        assert_eq!(failures, 1, "an undecodable body is a failure");
        task.await.unwrap();

        // Outside any scope nothing is counted, and nothing panics.
        note_request_failure();
    }

    #[tokio::test(start_paused = true)]
    async fn retries_and_concurrent_lookups_share_cooldown() {
        let _clock = TestClock::start();
        let (url, task) =
            scripted_server(vec![(503, "Retry-After: 3\r\n"), (200, ""), (200, "")]).await;
        let client = RateLimiter::new("test");
        let clone = client.clone();
        let (a, b) = tokio::join!(lookup(&client, &url, "a"), lookup(&clone, &url, "b"));
        assert_eq!(a.as_deref(), Some("found"));
        assert_eq!(b.as_deref(), Some("found"));
        let times = task.await.unwrap();
        assert!(times[1] - times[0] >= Duration::from_secs(3));
        assert!(times[2] - times[1] >= Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_provider_is_not_blocked_and_non_gets_are_not_sent() {
        let _clock = TestClock::start();
        let blocked = RateLimiter::new("blocked");
        blocked.state.lock().await.postpone(Duration::from_mins(2));
        let (url, task) = scripted_server(vec![(200, "")]).await;
        let other = RateLimiter::new("other");
        let http = reqwest::Client::new();
        assert!(
            blocked
                .send_get(http.get(&url), Duration::ZERO)
                .await
                .is_none()
        );
        assert!(
            other
                .send_get(http.post(&url), Duration::ZERO)
                .await
                .is_none()
        );
        let response = other
            .send_get(http.get(&url), Duration::ZERO)
            .await
            .unwrap();
        assert!(response.text().await.unwrap().contains("found"));
        assert_eq!(task.await.unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limited_500_retries_preserving_request_details() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let _clock = TestClock::start();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for status in [500, 200] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&chunk[..n]);
                }
                let request = String::from_utf8_lossy(&bytes);
                assert!(request.contains("/metadata?id=123"));
                assert!(request.contains("authorization: Bearer test-token"));
                stream.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").as_bytes()).await.unwrap();
            }
        });
        let limiter = RateLimiter::new("another-provider");
        let value: Option<serde_json::Value> = limiter
            .get_json(
                reqwest::Client::new()
                    .get(format!("{url}/metadata"))
                    .query(&[("id", "123")])
                    .bearer_auth("test-token"),
                Duration::ZERO,
            )
            .await;
        assert!(value.is_some());
        assert_eq!(limiter.state.lock().await.failures, 1);
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_retries_preserve_backoff() {
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![(503, "Retry-After: 0\r\n"); 4]).await;
        let client = RateLimiter::new("test");
        assert!(lookup(&client, &url, "a").await.is_none());
        let times = task.await.unwrap();
        for (i, pair) in times.windows(2).enumerate() {
            assert!(pair[1] - pair[0] >= Duration::from_secs(2 << i));
        }
        let rate = client.state.lock().await;
        assert_eq!(rate.failures, 4);
        assert!(
            rate.next.unwrap().saturating_duration_since(Instant::now()) > Duration::from_secs(15)
        );
    }

    /// The metric result of a request: a 429 whose `Retry-After` outlasts the
    /// wait for its retry was sent, so it `failed`; the next request, never
    /// sent because of that cooldown, was `skipped`.
    #[tokio::test(start_paused = true)]
    async fn a_sent_request_that_gives_up_on_a_cooldown_failed_the_next_one_skipped() {
        use crate::metrics::RequestResult;
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![(429, "Retry-After: 120\r\n")]).await;
        let limiter = RateLimiter::new("test");
        let http = reqwest::Client::new();
        let mut sent = 0;
        let first = limiter
            .execute(
                http.clone(),
                http.get(&url).build().unwrap(),
                Duration::ZERO,
                GET_ATTEMPTS,
                &mut sent,
            )
            .await;
        assert!(matches!(first, Err(RequestError::Cooldown)));
        assert_eq!(sent, 1);
        assert_eq!(request_result(&first, sent), RequestResult::Failed);
        let mut sent = 0;
        let second = limiter
            .execute(
                http.clone(),
                http.get(&url).build().unwrap(),
                Duration::ZERO,
                GET_ATTEMPTS,
                &mut sent,
            )
            .await;
        assert!(matches!(second, Err(RequestError::Cooldown)));
        assert_eq!(request_result(&second, sent), RequestResult::Skipped);
        assert_eq!(task.await.unwrap().len(), 1);
        // Answers: a success, a 404, and a 503 that outlived its retries.
        for (script, want, attempts) in [
            (vec![(200, "")], RequestResult::Ok, 1),
            (vec![(404, "")], RequestResult::NotFound, 1),
            (
                vec![(503, "Retry-After: 0\r\n"); 4],
                RequestResult::Failed,
                4,
            ),
        ] {
            let (url, task) = scripted_server(script).await;
            let limiter = RateLimiter::new("test");
            let mut sent = 0;
            let result = limiter
                .execute(
                    http.clone(),
                    http.get(&url).build().unwrap(),
                    Duration::ZERO,
                    GET_ATTEMPTS,
                    &mut sent,
                )
                .await;
            assert_eq!(sent, attempts);
            assert_eq!(request_result(&result, sent), want);
            task.await.unwrap();
        }
    }

    /// A clone counted under another label is the same gate: a cooldown the
    /// server set through one holds the other back too.
    #[tokio::test(start_paused = true)]
    async fn a_relabelled_clone_shares_the_cooldown() {
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![(429, "Retry-After: 120\r\n")]).await;
        let artwork = RateLimiter::new("https://cdn.example").counted_as("image");
        let subtitle = artwork.counted_as("opensubtitles");
        let http = reqwest::Client::new();
        let mut sent = 0;
        let first = artwork
            .execute(
                http.clone(),
                http.get(&url).build().unwrap(),
                Duration::ZERO,
                GET_ATTEMPTS,
                &mut sent,
            )
            .await;
        assert!(matches!(first, Err(RequestError::Cooldown)));
        let mut sent = 0;
        let second = subtitle
            .execute(
                http.clone(),
                http.get(&url).build().unwrap(),
                Duration::ZERO,
                GET_ATTEMPTS,
                &mut sent,
            )
            .await;
        assert!(matches!(second, Err(RequestError::Cooldown)));
        assert_eq!(sent, 0, "held back by the other label's cooldown");
        assert_eq!(task.await.unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn long_cooldown_skips_following_items_and_permanent_errors_do_not_retry() {
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![(429, "Retry-After: 120\r\n")]).await;
        let client = RateLimiter::new("test");
        assert!(lookup(&client, &url, "a").await.is_none());
        assert!(lookup(&client, &url, "b").await.is_none());
        assert_eq!(task.await.unwrap().len(), 1);
        let (url, task) = scripted_server(vec![(400, "")]).await;
        let client = RateLimiter::new("test");
        assert!(lookup(&client, &url, "a").await.is_none());
        assert_eq!(client.state.lock().await.failures, 0);
        assert_eq!(task.await.unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn successful_response_with_exhausted_quota_delays_next_lookup() {
        let _clock = TestClock::start();
        let (url, task) = scripted_server(vec![(200, "Retry-After: 2\r\n"), (200, "")]).await;
        let client = RateLimiter::new("test");
        assert!(lookup(&client, &url, "a").await.is_some());
        assert!(lookup(&client, &url, "b").await.is_some());
        let times = task.await.unwrap();
        assert!(times[1] - times[0] >= Duration::from_secs(2));
    }
}
