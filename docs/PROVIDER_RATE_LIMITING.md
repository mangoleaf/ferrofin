# Shared metadata-provider rate limiting

`ferrofin_providers::rate_limit::RateLimiter` handles request pacing, response
quota headers, and transient failures independently of any provider schema.
MusicBrainz, OMDb, TMDb, TVDB, TheAudioDB, fanart.tv, ListenBrainz Labs,
LRCLIB, and Studio Images use it; OpenSubtitles is the exception, with a
policy of its own ([below](#opensubtitles)). Each provider client owns an
independent instance; cloning a client shares only that provider's state.
Artwork downloads share separate gates by URL origin (scheme, host, port), so
one image host's cooldown does not block another host or metadata API.

Create one limiter per quota (normally a provider host/account) and keep it on
the provider client. Clone that limiter for callers sharing the quota: clones
share cooldown state. Separate limiters are independent, so an outage at one
provider does not block another. Creating a limiter for each request would
lose pacing and cooldown state.

```rust,no_run
use std::time::Duration;
use ferrofin_providers::rate_limit::RateLimiter;

# async fn example() {
let http = reqwest::Client::new();
let limiter = RateLimiter::new("example-provider");
let request = http.get("https://metadata.example/releases")
    .query(&[("title", "Example")]);
let metadata: Option<serde_json::Value> = limiter
    .get_json(request, Duration::ZERO)
    .await;
# }
```

`send_get` returns a successful `reqwest::Response` for providers that need
text, XML, bytes or custom decoding. `get_json` adds JSON deserialization.
`send_request` returns HTTP responses, including unsuccessful statuses, for
callers that need provider-specific error handling. GETs can be retried; POSTs
(such as TVDB login) are sent once, while still observing/updating the same
provider's quota and cooldown. OpenSubtitles, which retries its POSTs, is the
exception ([below](#opensubtitles)). The
GET-only convenience methods continue to reject non-GET requests.
Callers retain control of request construction, authentication and minimum
spacing. Request headers and query parameters survive retries. Explicit request
timeouts are preserved; the
fallback timeout is 20 seconds per attempt.

## Header-driven pacing

Providers other than MusicBrainz and ListenBrainz Labs use zero fixed spacing. A successful response
without quota headers introduces no timed throttle. An unexpired quota learned
from an earlier response still applies if subsequent responses omit headers.
Failures still activate bounded retries and adaptive backoff, even without
headers; absence of headers does not mean an unavailable service should be
hammered.

MusicBrainz retains its documented public-server minimum of one request per
second (and its configurable interval). This is an upstream per-IP requirement,
not a Jellyfin heuristic; global quota headers are not a substitute for it.
A live successful MusicBrainz response checked during this change included
`X-RateLimit-Limit`, `X-RateLimit-Remaining`, and `X-RateLimit-Reset`.

A successful request to the actual ListenBrainz Labs `/similar-artists/json`
endpoint returned no quota headers. Labs therefore retains Jellyfin's conservative
one-second default/minimum for the public server, in addition to header-aware
pacing and failure backoff. Its request interval is configurable for mirrors;
the public server cannot be configured below one second. A missing quota header
does not disable this provider-specific minimum. The separate main ListenBrainz
API documents both quota headers and a one-call-per-second policy.

Sources: [MusicBrainz policy](https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting)
and [main ListenBrainz API policy](https://listenbrainz.readthedocs.io/en/latest/users/api/index.html).

## Retry and cooldown policy

- Requests are serialized through receipt of response headers. The supplied
  minimum interval applies to initial requests and retries.
- HTTP 408, 429, 500, 502, 503 and 504, and transient request/timeout failures,
  receive at most four attempts per GET lookup; other methods get one attempt.
- A connection failure makes one attempt and opens the circuit immediately.
  Later lookups skip without sleeping until its backoff deadline permits a
  probe. Repeated failures increase the cooldown instead of stalling each item.
- Six accumulated transient failures also explicitly open the circuit until
  its deadline. This does not depend on jitter exceeding the maximum wait.
- Failures increase a shared pacing penalty to 2, 4, 8, 16, 32, then 60 seconds,
  with up to 255 milliseconds of jitter on retries. Successful calls retain
  that minimum spacing. After a minute without failure and at least five
  consecutive successes, the penalty drops one level. Each further five
  successes drops another level; recovery is logged only when it reaches zero.
  A single successful call or permanent HTTP error does not reset congestion.
- `Retry-After` (seconds or HTTP date) is a minimum delay. Missing, zero or
  malformed values do not disable backoff.
- `X-RateLimit-Remaining` and the Unix timestamp in `X-RateLimit-Reset` are
  retained as a quota window. `X-RateLimit-Reset-In` is supported as relative
  seconds and preferred over the epoch value. Integer `RateLimit-Remaining`
  and relative `RateLimit-Reset` headers are also supported. Requests are spread
  across the remaining budget;
  each dispatch consumes one slot even if its response omits quota headers.
  An exhausted budget blocks requests until reset. Response `Date` provides
  the clock reference, with one second of reset-boundary slack because these
  headers have whole-second precision. Successful responses update quota too.
  Shared global quotas can still be consumed by other clients after a response;
  these headers cannot guarantee that the next request will be accepted.
- A pending wait longer than the configured maximum (default one minute) skips
  the call immediately, retaining
  the cooldown. Exhausted retries and cancellation also retain pacing state.
- The GET/JSON convenience methods return `None` for permanent errors,
  exhausted retries and JSON parse failures. `send_request` preserves the last
  HTTP response or returns a transport/cooldown error.
  A caller must not treat that as proof that the metadata does not exist.

Backoff entry is logged once per outage at WARN. Permanent HTTP rejections and
JSON parse failures remain WARN, with the MusicBrainz path or OMDb IMDb id.
The first quota-only skip is also WARN; when lookups resume, INFO includes the
number skipped during cooldown. Gradual outage recovery is logged separately.
Download limiter labels contain the URL origin, never signed paths or queries.
Transport errors omit URLs to protect API keys. The gate coordinates callers
within one process, not separate processes sharing an external IP. Upstream
overload can still reject compliant requests.

## OpenSubtitles

OpenSubtitles is the exception to all of the above (owner decision
2026-12-16): its requests follow the OpenSubtitles plugin's own policy, its
`ClientSideRateLimitedHandler` and `ApiBackoff` (jellyfin-plugin-opensubtitles
`de36d5c`), ported in
`crates/ferrofin-providers/src/opensubtitles/client_side_rate_limiter.rs`. It
covers every OpenSubtitles request: the login and logout, the account and
language reads, the searches, the download-link POST and the GET of the link.

- At most 5 requests start in each one-second window; the rest wait for a
  later window, oldest first, up to 1000 waiting. Past that, a request gets a
  429 without being sent.
- A 429 sets a backoff shared by every OpenSubtitles request: `Retry-After`
  (seconds or an HTTP date), else `ratelimit-reset` (seconds), else 1, 2, 4 …
  seconds by the 429s in a row, at most 15 minutes. A later 429 only moves it
  later. Any other answer starts the doubling over, except a 426 and a 502
  that is tried again.
- A request facing a backoff of 10 seconds or less waits it out. A longer one
  fails at once with a 429 that was never sent, whose `Retry-After` and
  `x-reason` say the time left.
- A 429 is tried again while its backoff is 10 seconds or less, and a 502
  after 500 ms, then 1 s: at most 3 tries in all, POSTs included.
- A `426 Upgrade Required` stops every OpenSubtitles request until the server
  restarts, logged once at error: searches find nothing, and downloads and the
  login check fail with a message to update Ferrofin.
- A search answered 429, sent or not, finds nothing. It is logged at warn at
  most once a minute however many videos a run searches (`0f420c3`).

From the shared limiter it keeps the per-attempt timeout
(`FERROFIN_PROVIDER_TIMEOUT_SECONDS`), the request metrics
(`provider="opensubtitles"`, where an answer given without sending counts as
`skipped`) and the failure count a metadata refresh reads. It drops the
circuit, the adaptive backoff, the quota-header pacing and
`FERROFIN_PROVIDER_MAX_WAIT_SECONDS`: each would hold back or skip requests
the plugin's policy sends, or wait longer than its 10 seconds.

## Settings

Resolved with the rest of the bootstrap configuration (the variable, else the `config.toml`
key, else the default; see [CONFIG.md](CONFIG.md)) and handed to every limiter for each server
lifetime, so a change applies at the next restart, Dashboard → Restart included. A limiter reads
them when it sends, so limiters made before the restart see the new values too:

| Environment variable | `config.toml` key | Default | Range | Meaning |
| --- | --- | --- | --- | --- |
| `FERROFIN_PROVIDER_TIMEOUT_SECONDS` | `provider_timeout_seconds` | 20 | 10–60 | Default timeout per HTTP attempt; an explicitly set request timeout takes precedence. |
| `FERROFIN_PROVIDER_MAX_WAIT_SECONDS` | `provider_max_wait_seconds` | 60 | 30–300 | Maximum pending pacing/quota wait before skipping a lookup. Open circuits always skip until their probe deadline. OpenSubtitles waits at most 10 seconds instead ([above](#opensubtitles)). |

A variable that is not a whole number logs a warning and is ignored, so the `config.toml` value
or the default applies; a value outside the range logs a warning and is clamped to it.
The timeout runs to the end of the response body. Every response body also stops at
[`image_download_max_mb`](CONFIG.md#remote-images).
Attempts, the adaptive backoff cap, recovery streak/quiet period, and jitter
remain internal policy rather than user settings. The gate deliberately holds
its lock through response headers; supporting concurrent in-flight requests
would require quota reservations and coordinated response updates.
