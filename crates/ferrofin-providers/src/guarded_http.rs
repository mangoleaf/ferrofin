//! GETs of a URL a third party chose, under a [`DestinationPolicy`].
//!
//! An image a content source names and the subtitle link OpenSubtitles
//! answers with are both fetched here, so that neither can make the server
//! reach an address its policy refuses: each request and each redirect hop is
//! vetted before it is sent, and redirects are followed here, not by the
//! client, so that none goes unvetted. Each kind of fetch names its own
//! policy and its own allow-list ([`FetchKind`]): image downloads
//! (`image_private_http_allow`, gl-1096) and subtitle links
//! (`subtitle_private_http_allow`, gl-1160).
//!
//! Upstream follows redirects anywhere with a default `HttpClient`, both for
//! images and in the OpenSubtitles plugin; the guard is an accepted
//! divergence (owner decisions 2026-10-31 and 2026-11-03). Like that client,
//! a fetch never follows a redirect from https to http, and its clients have
//! the provider defaults ([`crate::http_client`]).

use crate::destination::{self, DestinationPolicy, DestinationRefused, PublicOnlyResolver};
use crate::rate_limit::{LimitedRequest as _, RateLimiter, RequestError, request_limits};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Why a URL, or a redirect, whose scheme is not http or https is not sent.
const OTHER_SCHEME: &str = "a URL with a scheme other than http or https";

/// The gate of each origin [`limiter_for`] was asked for.
static LIMITERS: OnceLock<Mutex<HashMap<String, RateLimiter>>> = OnceLock::new();

/// Image/CDN quotas are independent of metadata API quotas. Share a gate by
/// origin across download callers, never one gate across unrelated hosts.
///
/// `label` is only the provider the caller's downloads are counted under
/// (`ferrofin_metadata_provider_requests_total{provider}`): `image` for
/// artwork, `opensubtitles` for a subtitle file. It never picks the gate:
/// every caller of one origin shares its pacing and cooldowns whatever it is
/// counted as (METRICS.md rule 6).
pub(crate) fn limiter_for(url: &str, label: &'static str) -> RateLimiter {
    let origin = reqwest::Url::parse(url).map_or_default(|url| url.origin().ascii_serialization());
    LIMITERS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(origin)
        .or_insert_with_key(|origin| RateLimiter::new(origin.clone()))
        .counted_as(label)
}

/// What a guarded fetch is, for its limiter and its log lines.
pub(crate) struct FetchKind {
    /// The `provider` label its requests are counted under
    /// ([`limiter_for`]).
    label: &'static str,
    /// What one fetch gets, in log lines: `remote image`, `subtitle`.
    noun: &'static str,
    /// The fetches as a whole, in log lines: `image downloads`.
    plural: &'static str,
    /// What lets a refused destination through, for the first refusal's
    /// warning: the setting, and anything else that exempts a host.
    allowed_by: &'static str,
    /// The `User-Agent` each request sends, if any.
    user_agent: Option<&'static str>,
    /// Whether a refusal was logged at `warn` yet.
    refusal_warned: AtomicBool,
    /// Whether a name unresolvable behind a proxy was logged at `warn` yet.
    proxy_warned: AtomicBool,
}

impl FetchKind {
    /// A kind of fetch; see the fields.
    pub(crate) const fn new(
        label: &'static str,
        noun: &'static str,
        plural: &'static str,
        allowed_by: &'static str,
        user_agent: Option<&'static str>,
    ) -> Self {
        Self {
            label,
            noun,
            plural,
            allowed_by,
            user_agent,
            refusal_warned: AtomicBool::new(false),
            proxy_warned: AtomicBool::new(false),
        }
    }

    /// Logs a refused destination: the first of the process at `warn`, naming
    /// what allows it, the rest at `debug`, since a playlist or a library can
    /// hold any number of them.
    fn refused(&self, host: &str, address: IpAddr) {
        if self.refusal_warned.swap(true, Ordering::Relaxed) {
            tracing::debug!(%host, %address, "{} refused: private address", self.noun);
        } else {
            tracing::warn!(
                %host,
                %address,
                "{} refused: the host is at a private address, which {} may not reach unless {}; \
                 further refusals are logged at debug",
                self.noun,
                self.plural,
                self.allowed_by,
            );
        }
    }

    /// Logs, once per process at `warn`, that behind a proxy a host the
    /// server cannot resolve is not sent: it could not be checked.
    fn unresolvable_behind_a_proxy(&self, host: &str) {
        if !self.proxy_warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                %host,
                "{} not downloaded: behind an HTTP proxy, {} go only to hosts the server can \
                 resolve itself, to check their address; further ones are logged at debug",
                self.noun,
                self.plural,
            );
        }
    }

    /// A request that could not be sent, or a redirect that could not be
    /// followed: a failure of the provider, counted as the limiter counts one
    /// (reqwest's own redirect errors used to come back through it), and
    /// logged at `debug`, since a library can hold any number.
    fn unsent(&self, reason: &'static str) -> SendError {
        crate::rate_limit::note_request_failure();
        tracing::debug!(
            item_id = crate::rate_limit::request_item(),
            reason,
            "{} not downloaded",
            self.noun
        );
        SendError::Failed(reason)
    }
}

/// Why [`GuardedHttp::send`] has no response.
#[derive(Debug)]
pub(crate) enum SendError {
    /// A destination the policy refuses: a private address nothing exempts.
    /// The refusal's log line names the host and the address.
    Refused,
    /// The request through the origin's limiter (or the caller's sender,
    /// [`GuardedHttp::send_with`]) failed: a transport failure or a cooldown.
    Request(RequestError),
    /// No request could be made: a URL that does not parse or whose scheme
    /// is not http or https, a redirect to another scheme, from https to
    /// http or past
    /// [`MAX_REDIRECTS`](ferrofin_util::http_client::MAX_REDIRECTS), a name
    /// a proxy would resolve that the server cannot, or a client that could
    /// not be built.
    Failed(&'static str),
}

/// A response, and whether a redirect led to it.
pub(crate) struct Fetched {
    /// The answer: never a redirect still to follow.
    pub(crate) response: reqwest::Response,
    /// Whether a redirect led to it.
    pub(crate) redirected: bool,
}

/// The clients a kind of fetch goes through, and the destinations it refuses
/// ([`DestinationPolicy`]).
pub(crate) struct GuardedHttp {
    /// Direct connections, with no proxy: every name it resolves goes through
    /// [`PublicOnlyResolver`], so the address it connects to is one the policy
    /// was asked about, even if the name's answer changed since the check (DNS
    /// rebinding). `None` when it could not be built: every fetch then
    /// fails, rather than going out unguarded.
    vetted: Option<reqwest::Client>,
    /// Set when the environment configures a proxy
    /// ([`destination::environment_proxies`]): the client that goes through
    /// it. The proxy resolves names itself, out of the resolver's sight, so a
    /// name is checked on the server's own answer before each request; a host
    /// it reaches directly (one `NO_PROXY` lists, or of a scheme no proxy
    /// variable covers) is vetted again when its resolver
    /// ([`PublicOnlyResolver::except_proxies`]) connects to it. One client
    /// serves every request, so its connections are reused (gl-1270).
    proxied: Option<reqwest::Client>,
    policy: Arc<dyn DestinationPolicy>,
    kind: &'static FetchKind,
}

impl GuardedHttp {
    /// Clients refusing what `policy` refuses, through the environment's
    /// proxy when `proxy_hosts` is set: the proxies' hosts.
    pub(crate) fn new(
        policy: Arc<dyn DestinationPolicy>,
        proxy_hosts: Option<Vec<String>>,
        kind: &'static FetchKind,
    ) -> Self {
        let vetted = crate::http_client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(PublicOnlyResolver::new(Arc::clone(&policy))))
            .build()
            .ok();
        let proxied = proxy_hosts.and_then(|proxy_hosts| {
            crate::http_client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(Arc::new(PublicOnlyResolver::except_proxies(
                    Arc::clone(&policy),
                    proxy_hosts,
                )))
                .build()
                .ok()
        });
        Self {
            vetted,
            proxied,
            policy,
            kind,
        }
    }

    /// Clients refusing what `policy` refuses, through the process
    /// environment's proxy if it configures one.
    pub(crate) fn with_environment_proxy(
        policy: Arc<dyn DestinationPolicy>,
        kind: &'static FetchKind,
    ) -> Self {
        Self::new(
            policy,
            destination::environment_proxies(|name| std::env::var_os(name)),
            kind,
        )
    }

    /// GETs `url` through its origin's limiter, following redirects up to
    /// [`MAX_REDIRECTS`](ferrofin_util::http_client::MAX_REDIRECTS) and
    /// vetting the destination of each.
    pub(crate) async fn send(&self, url: &str) -> Result<Fetched, SendError> {
        let label = self.kind.label;
        self.send_with(url, |request| {
            let limiter = limiter_for(url, label);
            async move { request.send_limited(&limiter).await }
        })
        .await
    }

    /// [`send`](Self::send) for an address a plugin named: a redirect is not
    /// followed, since it may lead to a host the plugin may not contact.
    pub(crate) async fn send_unredirected(&self, url: &str) -> Result<Fetched, SendError> {
        let label = self.kind.label;
        self.send_hops(url, false, |request| {
            let limiter = limiter_for(url, label);
            async move { request.send_limited(&limiter).await }
        })
        .await
    }

    /// [`send`](Self::send) through [`RateLimiter::send_once`]: no request is
    /// retried.
    pub(crate) async fn send_once(&self, url: &str) -> Result<Fetched, SendError> {
        let label = self.kind.label;
        self.send_with(url, |request| {
            let limiter = limiter_for(url, label);
            async move { limiter.send_once(request).await }
        })
        .await
    }

    /// [`send`](Self::send), each request (the first and every redirect's)
    /// sent by `send` instead of through the origin's limiter: an
    /// OpenSubtitles download link goes through that provider's own policy,
    /// with its `Api-Key` (gl-2132).
    pub(crate) async fn send_with<Fut>(
        &self,
        url: &str,
        send: impl Fn(reqwest::RequestBuilder) -> Fut,
    ) -> Result<Fetched, SendError>
    where
        Fut: Future<Output = Result<reqwest::Response, RequestError>>,
    {
        self.send_hops(url, true, send).await
    }

    /// [`send_with`](Self::send_with), a redirect being a failure unless
    /// `follow_redirects`.
    async fn send_hops<Fut>(
        &self,
        url: &str,
        follow_redirects: bool,
        send: impl Fn(reqwest::RequestBuilder) -> Fut,
    ) -> Result<Fetched, SendError>
    where
        Fut: Future<Output = Result<reqwest::Response, RequestError>>,
    {
        let mut current =
            reqwest::Url::parse(url).map_err(|_| SendError::Failed("a URL that does not parse"))?;
        // Before the limiter: a gate is only ever picked for an http or https URL.
        if !matches!(current.scheme(), "http" | "https") {
            return Err(self.kind.unsent(OTHER_SCHEME));
        }
        // Every URL asked for so far, as reqwest's redirect policy sees them.
        let mut previous = vec![current.clone()];
        loop {
            let client = self.client_for(&current).await?;
            let mut request = client.get(current.clone());
            if let Some(agent) = self.kind.user_agent {
                request = request.header(reqwest::header::USER_AGENT, agent);
            }
            let response = send(request).await.map_err(SendError::Request)?;
            let Some(next) = redirect_target(&response, &current) else {
                if crate::rate_limit::is_redirect_to_follow(&response) {
                    // The limiter took it for a hop to follow.
                    return Err(self
                        .kind
                        .unsent("a redirect whose Location cannot be followed"));
                }
                return Ok(Fetched {
                    response,
                    redirected: previous.len() > 1,
                });
            };
            if !follow_redirects {
                return Err(self
                    .kind
                    .unsent("a redirect from an address a plugin named"));
            }
            // The provider client's rule: past MAX_REDIRECTS, or https to http.
            if let Some(reason) = ferrofin_util::http_client::redirect_refusal(&previous, &next) {
                return Err(self.kind.unsent(reason));
            }
            previous.push(next.clone());
            current = next;
        }
    }

    /// The client to send a request for `url` with, once its destination
    /// passed the policy.
    async fn client_for(&self, url: &reqwest::Url) -> Result<reqwest::Client, SendError> {
        let kind = self.kind;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(kind.unsent(OTHER_SCHEME));
        }
        let host = url
            .host_str()
            .ok_or_else(|| kind.unsent("a URL with no host"))?;
        // An address literal reaches no resolver, so it is vetted here.
        if let Ok(address) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
            if self.policy.refuses(host, address).await {
                kind.refused(host, address);
                return Err(SendError::Refused);
            }
            return self
                .proxied
                .as_ref()
                .or(self.vetted.as_ref())
                .cloned()
                .ok_or_else(|| kind.unsent("the HTTP client could not be built"));
        }
        // A name is vetted here too, so that a refusal is told apart from a
        // connection failure; the vetted client's resolver vets it again when
        // it connects. One that does not resolve, or not within the request
        // timeout, goes on to fail the way it always did, as a connection
        // failure, unless a proxy would resolve it.
        let port = url.port_or_known_default().unwrap_or_default();
        let lookup = destination::resolve_vetted(self.policy.as_ref(), host, port);
        let resolved = match tokio::time::timeout(request_limits().timeout, lookup).await {
            Ok(Ok(_)) => true,
            Ok(Err(DestinationRefused::Private { host, address })) => {
                kind.refused(&host, address);
                return Err(SendError::Refused);
            }
            Ok(Err(_)) | Err(_) => false,
        };
        let Some(proxied) = &self.proxied else {
            return self
                .vetted
                .clone()
                .ok_or_else(|| kind.unsent("the HTTP client could not be built"));
        };
        // Through the proxy, or straight to the host if the proxy settings
        // do not cover it, where the proxied client's resolver vets it again.
        if !resolved {
            kind.unresolvable_behind_a_proxy(host);
            return Err(kind.unsent("a host the server cannot resolve, behind a proxy"));
        }
        Ok(proxied.clone())
    }
}

#[cfg(test)]
impl GuardedHttp {
    /// Clients that refuse nothing, for a test serving on loopback.
    pub(crate) fn open(kind: &'static FetchKind) -> Self {
        let nothing: fn(IpAddr) -> bool = |_| false;
        Self::new(Arc::new(nothing), None, kind)
    }
}

/// Where a redirect response sends the request next: the statuses reqwest's
/// own policy follows (301, 302, 303, 307, 308), with a `Location` that
/// resolves against `current`. `None` for any other response, which is the
/// answer.
fn redirect_target(response: &reqwest::Response, current: &reqwest::Url) -> Option<reqwest::Url> {
    if !crate::rate_limit::REDIRECT_STATUSES.contains(&response.status()) {
        return None;
    }
    let location = response.headers().get(reqwest::header::LOCATION)?;
    // UTF-8, not just visible ASCII, as reqwest's own policy reads it.
    current
        .join(std::str::from_utf8(location.as_bytes()).ok()?)
        .ok()
}

#[cfg(test)]
mod tests {
    static KIND: super::FetchKind =
        super::FetchKind::new(crate::metrics::IMAGE, "image", "images", "nothing", None);

    /// The label never picks the gate: an artwork download and a subtitle
    /// download from one origin share its pacing and cooldowns, each counted
    /// under its own provider; another origin has a gate of its own.
    #[test]
    fn two_labels_on_one_origin_share_one_gate() {
        let artwork = super::limiter_for("https://cdn.example/poster.jpg", crate::metrics::IMAGE);
        let subtitle = super::limiter_for("https://cdn.example/file.srt", "opensubtitles");
        let other = super::limiter_for("https://elsewhere.example/poster.jpg", "image");
        assert!(artwork.shares_gate_with(&subtitle));
        assert!(!artwork.shares_gate_with(&other));
        assert_eq!(artwork.metric_label(), "image");
        assert_eq!(subtitle.metric_label(), "opensubtitles");
    }

    /// A URL whose scheme is not http or https is refused before a limiter
    /// is picked for it: no gate is made for the origin it names.
    #[tokio::test]
    async fn a_url_of_another_scheme_is_refused_before_a_limiter_is_picked() {
        let http = super::GuardedHttp::open(&KIND);
        for (url, origin) in [
            ("ftp://unpicked.example/a.png", "ftp://unpicked.example"),
            (
                "blob:https://unpicked.example/a.png",
                "https://unpicked.example",
            ),
        ] {
            let Err(error) = http.send(url).await else {
                panic!("{url} was sent");
            };
            assert!(
                matches!(error, super::SendError::Failed(super::OTHER_SCHEME)),
                "{url}: {error:?}"
            );
            let limiters = super::LIMITERS
                .get_or_init(std::sync::Mutex::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(!limiters.contains_key(origin), "{url} picked a limiter");
        }
    }

    /// gl-1270: with a proxy configured, the requests to a named host go
    /// through one client, so the second reuses the first's connection
    /// instead of building a client and connecting again. (No proxy is set
    /// in the test's environment, so the client reaches the host directly,
    /// as one the proxy settings do not cover, and its resolver vets it.)
    #[tokio::test]
    async fn behind_a_proxy_requests_to_a_named_host_share_a_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // Held on `::1` too, which `localhost` tries first (gl-1387).
        let (listener, _ipv6) = crate::mock_http::loopback_listener().await;
        let port = listener.local_addr().expect("address").port();
        let connections = std::sync::Arc::new(AtomicUsize::new(0));
        let server = tokio::spawn({
            let connections = std::sync::Arc::clone(&connections);
            async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    connections.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let (mut buffer, mut request) = ([0; 4096], Vec::new());
                        while let Ok(read @ 1..) = socket.read(&mut buffer).await {
                            request.extend_from_slice(&buffer[..read]);
                            // A GET has no body: its head ends the request.
                            if !request.ends_with(b"\r\n\r\n") {
                                continue;
                            }
                            request.clear();
                            let kept_alive = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                            if socket.write_all(kept_alive).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            }
        });
        let nothing: fn(std::net::IpAddr) -> bool = |_| false;
        let http = super::GuardedHttp::new(std::sync::Arc::new(nothing), Some(Vec::new()), &KIND);
        for _ in 0..2 {
            let fetched = http
                .send(&format!("http://localhost:{port}/a.png"))
                .await
                .expect("sent");
            assert_eq!(fetched.response.text().await.expect("body"), "ok");
        }
        server.abort();
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }

    /// gl-1795: the proxied client vets every name it resolves itself (a
    /// host it reaches directly), so no per-host pin has to outlive the
    /// request: a name the policy refuses is refused at connect, and nothing
    /// reaches the server behind it. (No proxy is set in the test's
    /// environment, so the client reaches `localhost` directly.)
    #[tokio::test]
    async fn the_proxied_client_vets_a_name_it_connects_to() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_raw(vec![MockServer::raw_ok("", b"ok")]).await;
        let port = server.base_url.rsplit(':').next().expect("port");
        let loopback: fn(std::net::IpAddr) -> bool = |address| address.is_loopback();
        let http = super::GuardedHttp::new(std::sync::Arc::new(loopback), Some(Vec::new()), &KIND);
        let proxied = http.proxied.clone().expect("a proxied client");

        let error = proxied
            .get(format!("http://localhost:{port}/a.png"))
            .send()
            .await
            .expect_err("a loopback name is refused");
        let refused = std::iter::successors(
            Some(&error as &(dyn std::error::Error + 'static)),
            |cause| cause.source(),
        )
        .find_map(|cause| cause.downcast_ref::<crate::destination::DestinationRefused>());
        assert!(
            matches!(
                refused,
                Some(crate::destination::DestinationRefused::Private { host, .. })
                    if host == "localhost"
            ),
            "{error:?}"
        );
        assert_eq!(server.requests(), 0);
    }
}
