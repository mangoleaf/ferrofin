//! The E2 capability implementations behind the `ferrofin:plugin/host`
//! interface: host-mediated HTTP, read-only item queries, and media-segment
//! writes. Each is called synchronously from a plugin's runtime thread (a
//! plain OS thread — safe to block); async manager calls go through the
//! runtime `Handle` captured at wiring time.

use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

use tracing::debug;
use uuid::Uuid;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::MediaStreamType;
use ferrofin_model::media_segments::{MediaSegmentDto, MediaSegmentType};
use ferrofin_model::querying::ItemFields;
use ferrofin_providers::destination::{
    DestinationRefused, PrivateAllowList, PublicOnlyResolver, environment_proxies,
    is_private_address,
};
use ferrofin_traits::library::LibraryManager;
use ferrofin_traits::media_segments::MediaSegmentManager;
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
use ferrofin_traits::plugins::{PluginFilesHold, PluginManager};
use ferrofin_util::file_helper::FileStamp;
use ferrofin_util::source_url::redact_url;
use ferrofin_util::ticks::TICKS_PER_SECOND_F64;

use crate::bindings::types::{
    HttpRequest, HttpResponse, ItemChapter, ItemDetail, ItemPage, ItemPerson, ItemQuery, ItemScope,
    ItemStream, ItemSummary, ItemVersion, MediaSegment,
};
use crate::surroundings::ENTRIES_MAX;

/// The most rows one `query-items` call may return, regardless of the
/// guest's requested limit. Documented in the WIT contract; a plugin that
/// needs more asks for the next page.
/// Self-protective cap, not a tuning knob.
pub const MAX_QUERY_ROWS: u32 = 1000;

/// The most entries `provider-ids`, `studios` and `tags` may each hold in a
/// `query-items` call. Documented in the WIT contract.
pub const MAX_FILTER_VALUES: usize = 1000;

/// What a host function answers once the guest call it serves has no time
/// left. The guest's epoch deadline falls at or before that moment, so the
/// guest is interrupted at its next check and the call fails as an overrun;
/// only a guest that returns without one sees this text.
pub const OUT_OF_TIME: &str = "the plugin call is out of time";

/// `cx.handle.block_on(work)`, held to the guest call's `deadline`, so a host
/// wait never outlives the call it serves (and never trips the runtime's
/// watchdog). Past the deadline `work` is
/// dropped: a permit wait is abandoned, an ffmpeg child is killed. For reads
/// only: a write cancelled half-way is worse than one that runs over, so
/// writes keep their own bound and the runtime's watchdog covers them.
///
/// # Errors
/// [`OUT_OF_TIME`] once the deadline passes.
pub(crate) fn block_on_until<T>(
    cx: &Collaborators,
    deadline: std::time::Instant,
    work: impl std::future::Future<Output = T>,
) -> Result<T, String> {
    if deadline <= std::time::Instant::now() {
        return Err(OUT_OF_TIME.to_owned());
    }
    // The timer is made inside the runtime: the plugin thread has no context.
    cx.handle
        .block_on(async { tokio::time::timeout_at(deadline.into(), work).await })
        .map_err(|_| OUT_OF_TIME.to_owned())
}

/// The manager handles a plugin's host functions call into. Installed once
/// by the composition root after the managers exist (plugin **loading**
/// happens earlier, so a guest calling these during its own load gets a
/// clean "not available" error, not a hang).
pub struct Collaborators {
    /// Runtime handle for blocking on the async manager traits.
    pub handle: tokio::runtime::Handle,
    /// Read-only item queries, and which items a user may open.
    pub library: Arc<dyn LibraryManager>,
    /// Media-segment persistence.
    pub media_segments: Arc<dyn MediaSegmentManager>,
    /// Enabled-flag reads for the dynamic-metadata adapter (and any future
    /// host path that must self-gate outside a task run).
    pub plugins: Arc<dyn PluginManager>,
    /// User lookups, so a user-scoped query applies the user's library access
    /// and parental limits.
    pub users: Arc<dyn ferrofin_traits::library::UserManager>,
    /// The writes of a user's item data behind `set-user-data`.
    pub user_data: Arc<dyn ferrofin_traits::library::UserDataManager>,
    /// The item projection of the HTTP API: the watch state in summaries, and
    /// the cast, images and versions of `item-details`.
    pub dto: Arc<dyn ferrofin_traits::dto::DtoService>,
    /// The NextUp algorithm behind the `next-up` host function.
    pub tv: Arc<dyn ferrofin_traits::tv::TvSeriesManager>,
    /// Stream rows behind `media-info` (has-audio/has-video).
    pub media_streams: Arc<dyn ferrofin_traits::persistence::MediaStreamRepository>,
    /// The decoder behind `extract-audio`/`extract-frames`.
    pub extractor: Arc<dyn ferrofin_traits::media_analysis::MediaExtractor>,
    /// Lyric persistence behind `write-lyrics`.
    pub lyrics: Arc<dyn ferrofin_traits::stubs::LyricManager>,
    /// Subtitle persistence behind `write-subtitles`.
    pub subtitles: Arc<dyn ferrofin_traits::subtitles::SubtitleManager>,
    /// Collection creation/updates behind the plugin-owned collection fns.
    pub collections: Arc<dyn ferrofin_traits::collections::CollectionManager>,
    /// What collections and playlists hold, in their order.
    pub linked_children: Arc<dyn ferrofin_traits::persistence::LinkedChildrenService>,
    /// The "more like this" algorithm behind `similar-items`.
    pub similar_items: Arc<dyn ferrofin_traits::library::SimilarItemsManager>,
    /// Who is connected, and what they play.
    pub sessions: Arc<dyn ferrofin_traits::session::SessionManager>,
    /// What plugins put on item pages, behind `set-item-links`.
    pub page_rules: Arc<dyn ferrofin_traits::page_rules::PageRuleStore>,
    /// The resizer behind `item-image`.
    pub images: Arc<dyn ferrofin_traits::drawing::ImageProcessor>,
    /// Global analysis-decode budget shared by every plugin (per-plugin
    /// concurrency is already 1 — each plugin's calls serialize on its own
    /// runtime thread).
    pub analysis: Arc<tokio::sync::Semaphore>,
}

/// A plugin's declared public-egress allowlist, parsed once at load from
/// its `declared-egress` export. DENY BY DEFAULT: an empty policy grants no
/// public destination at all.
#[derive(Debug, Clone, Default)]
pub struct EgressPolicy {
    /// The plugin declared `*` — any public host (logged loudly at load).
    pub allow_any: bool,
    /// Exact hosts (lowercased) the plugin may contact.
    pub hosts: Vec<String>,
    /// `*.suffix` wildcard entries, stored as the lowercased suffix
    /// including the leading dot (`.fanart.tv`).
    pub suffixes: Vec<String>,
}

impl EgressPolicy {
    /// Parses the guest's declared entries (invalid/empty entries dropped).
    #[must_use]
    pub fn parse(declared: &[String]) -> Self {
        let mut policy = Self::default();
        for entry in declared {
            let entry = entry.trim().to_lowercase();
            if entry.is_empty() {
                continue;
            }
            if entry == "*" {
                policy.allow_any = true;
            } else if let Some(suffix) = entry.strip_prefix("*.") {
                policy.suffixes.push(format!(".{suffix}"));
            } else {
                policy.hosts.push(entry);
            }
        }
        policy
    }

    /// Whether `host` (a URL host string — name or IP literal) is declared.
    #[must_use]
    pub fn allows(&self, host: &str) -> bool {
        if self.allow_any {
            return true;
        }
        // url.host_str() brackets IPv6 literals (`[2001:db8::1]`) — strip
        // so a declared v6 literal can match.
        let host = host.trim_matches(['[', ']']).to_lowercase();
        self.hosts.contains(&host) || self.suffixes.iter().any(|s| host.ends_with(s.as_str()))
    }
}

/// The guest HTTP clients, built once per plugin host and shared by every
/// call, so connections are pooled and no call spawns a client runtime of its
/// own. The plugins share one set, but for each plugin the admin listed
/// private destinations for (`FERROFIN_WASM_PRIVATE_HTTP_ALLOW`): it has its
/// own, so no connection or resolver that may reach them is ever another
/// plugin's.
///
/// Every client refuses redirects (any destination policy would be bypassed
/// by a 302; a guest can follow `Location` itself) and presents the plugin
/// user agent. They differ in how a hostname is resolved:
/// - `open` resolves as the system does and honours an environment proxy.
///   It serves plugins the admin granted all of the private network
///   (`FERROFIN_WASM_PRIVATE_HTTP_ALLOW` holds the id alone, or `*`).
/// - `vetted` resolves through [`PublicOnlyResolver`] (the guard the image
///   downloads share), which refuses a name with any private or loopback
///   address the admin did not list, and never uses a proxy. The resolver vets
///   every resolution the client makes, new pooled connections included, and
///   the client connects only to the addresses it returned, so a short-TTL
///   record that alternates public and private cannot win a re-resolve race
///   (the DNS-rebinding TOCTOU).
///
/// A proxy resolves the destination itself, out of the resolver's sight. So
/// when the environment configures one (`environment_proxies`), a hostname
/// fetch under the policy is vetted before it is sent, and goes through a
/// third client, `proxied`, whose resolver
/// ([`PublicOnlyResolver::except_proxies`], the image downloads' too) vets
/// every name it resolves (a host it reaches directly: one `NO_PROXY` lists,
/// or of a scheme no proxy variable covers) the way `vetted`'s does; only the
/// proxies' own names resolve as the system does.
///
/// MUST be built on a blocking thread: `reqwest::blocking::Client`
/// construction (and drop) panics inside an async runtime context.
#[derive(Debug, Clone)]
pub struct GuestHttp {
    open: reqwest::blocking::Client,
    vetted: reqwest::blocking::Client,
    /// Built only when the environment configures a proxy.
    proxied: Option<reqwest::blocking::Client>,
    /// The private destinations the vetted resolver and the proxied path let
    /// through.
    private: PrivateAllowList,
}

impl GuestHttp {
    /// Builds the clients, each bounded by `call_timeout` unless a
    /// request sets its own. `private` lists the private destinations they
    /// may reach.
    ///
    /// # Errors
    /// The HTTP client could not be built (its TLS backend failed to
    /// initialise).
    pub fn new(
        call_timeout: std::time::Duration,
        private: PrivateAllowList,
    ) -> Result<Self, String> {
        Self::with_proxies(
            call_timeout,
            private,
            environment_proxies(|name: &str| std::env::var_os(name)),
        )
    }

    /// [`new`](Self::new) with the configured proxies' hosts, if any, so a
    /// test can take the proxied path.
    fn with_proxies(
        call_timeout: std::time::Duration,
        private: PrivateAllowList,
        proxy_hosts: Option<Vec<String>>,
    ) -> Result<Self, String> {
        let build = |builder: reqwest::blocking::ClientBuilder| {
            builder
                .timeout(call_timeout)
                .redirect(reqwest::redirect::Policy::none())
                // The guest gets the body as sent: nothing decoded for it.
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .user_agent(format!(
                    "ferrofin-wasm/{}",
                    ferrofin_health::RELEASE_VERSION
                ))
                .build()
                .map_err(|e| format!("building the guest http client: {e}"))
        };
        let proxied = proxy_hosts
            .map(|proxy_hosts| {
                build(reqwest::blocking::Client::builder().dns_resolver(Arc::new(
                    PublicOnlyResolver::except_proxies(Arc::new(private.clone()), proxy_hosts),
                )))
            })
            .transpose()?;
        Ok(Self {
            open: build(reqwest::blocking::Client::builder())?,
            vetted: build(
                reqwest::blocking::Client::builder()
                    .no_proxy()
                    .dns_resolver(Arc::new(PublicOnlyResolver::new(Arc::new(private.clone())))),
            )?,
            proxied,
            private,
        })
    }
}

/// Why a request made for a plugin has no answer, as the guest reads it.
#[derive(Debug, PartialEq, Eq)]
pub enum FetchError {
    /// Asking again would be refused again.
    Refused(String),
    /// The body is over this many bytes.
    TooLarge(usize),
    /// A later attempt may work: a transport failure, a timeout, or an error
    /// status of an image's server.
    Failed(String),
}

impl FetchError {
    fn refused(why: &str) -> Self {
        Self::Refused(why.to_owned())
    }

    fn into_text(self) -> String {
        match self {
            Self::Refused(why) | Self::Failed(why) => why,
            Self::TooLarge(cap) => {
                format!("response body exceeds the plugin memory limit ({cap} bytes)")
            }
        }
    }
}

/// Enforces the private-destination policy for one hostname before a
/// proxied request: every address the host resolves to must be public, or
/// one `private` lets it reach.
fn check_destination(
    url: &reqwest::Url,
    plugin_name: &str,
    private: &PrivateAllowList,
) -> Result<(), FetchError> {
    let host = url
        .host_str()
        .ok_or_else(|| FetchError::refused("url has no host"))?;
    let port = url.port_or_known_default().unwrap_or(443);
    // shortcut: this lookup is bounded by the system resolver, not by the
    // guest call's deadline (http-fetch's request is); resolve under the
    // deadline if a slow resolver behind a proxy ever trips the watchdog.
    let addrs: Vec<std::net::SocketAddr> = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))
        .map_err(|e| FetchError::Failed(format!("could not resolve `{host}`: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(FetchError::Failed(format!(
            "`{host}` resolved to no addresses"
        )));
    }
    match addrs.iter().find(|a| refused(private, host, a.ip())) {
        Some(address) => Err(FetchError::Refused(private_destination(
            host,
            address.ip(),
            plugin_name,
        ))),
        None => Ok(()),
    }
}

/// Whether `address`, which `host` led to, is a private one `private` does
/// not list.
fn refused(private: &PrivateAllowList, host: &str, address: std::net::IpAddr) -> bool {
    is_private_address(address) && !private.allows(host, address)
}

/// The guest-visible refusal of a private destination: the address class
/// and the setting that grants access.
fn private_destination(host: &str, address: std::net::IpAddr, plugin_name: &str) -> String {
    let address = address.to_canonical();
    format!(
        "destination `{host}` resolves to the private/loopback address {address}, which \
         plugins may not reach by default. To let the plugin `{plugin_name}` reach it, add \
         `<the plugin's id>={address}` to FERROFIN_WASM_PRIVATE_HTTP_ALLOW"
    )
}

/// The guest-visible text for a failed request: the resolver's refusal when
/// the vetted client refused the destination, the transport error otherwise.
/// A refusal or a failed lookup for a name other than the request's, which
/// can only be the proxy's own, is the server's business: the transport
/// error.
fn request_failure(error: reqwest::Error, plugin_name: &str) -> FetchError {
    let requested = error
        .url()
        .and_then(reqwest::Url::host_str)
        .unwrap_or_default();
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = cause {
        if let Some(refusal) = current.downcast_ref::<DestinationRefused>() {
            return match refusal {
                DestinationRefused::Private { host, address }
                    if host.eq_ignore_ascii_case(requested) =>
                {
                    FetchError::Refused(private_destination(host, *address, plugin_name))
                }
                DestinationRefused::Unresolvable { host: name, .. }
                | DestinationRefused::Empty { host: name }
                    if name.eq_ignore_ascii_case(requested) =>
                {
                    FetchError::Failed(refusal.to_string())
                }
                _ => break,
            };
        }
        cause = current.source();
    }
    // The address stays out: it may carry the plugin's key for the service.
    FetchError::Failed(format!("request failed: {}", error.without_url()))
}

/// Whether a plugin may name `host` (a URL's, a name or an IP literal) as a
/// destination at all: its artifact declares it, or the admin listed it for the
/// plugin or granted it all of the private network. Whether the host's address
/// may then be reached is decided when it is connected to.
#[must_use]
pub fn may_name_host(
    http: &GuestHttp,
    private_http_allowed: bool,
    egress: &EgressPolicy,
    host: &str,
) -> bool {
    private_http_allowed || egress.allows(host) || http.private.names(host)
}

/// Executes `http-fetch` for a guest: http/https only, private/loopback
/// destinations denied unless `http` lists them for the plugin or it may
/// reach all of them (`private_http_allowed`), response body capped at the
/// plugin's memory limit, destination debug-logged. `call_timeout` bounds the
/// whole request.
///
/// # Errors
/// Invalid URL/method/scheme, a denied private destination, a transport
/// failure, or an over-cap body — all as the guest-visible error string of
/// the WIT `result`.
pub fn http_fetch(
    http: &GuestHttp,
    plugin_name: &str,
    body_cap_bytes: usize,
    private_http_allowed: bool,
    egress: &EgressPolicy,
    call_timeout: std::time::Duration,
    request: &HttpRequest,
) -> Result<HttpResponse, String> {
    fetch(
        http,
        plugin_name,
        body_cap_bytes,
        private_http_allowed,
        egress,
        call_timeout,
        request,
    )
    .map_err(FetchError::into_text)
}

/// [`http_fetch`], telling a refusal from a failure.
fn fetch(
    http: &GuestHttp,
    plugin_name: &str,
    body_cap_bytes: usize,
    private_http_allowed: bool,
    egress: &EgressPolicy,
    call_timeout: std::time::Duration,
    request: &HttpRequest,
) -> Result<HttpResponse, FetchError> {
    let url: reqwest::Url = request
        .url
        .parse()
        .map_err(|e| FetchError::Refused(format!("invalid url: {e}")))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(FetchError::Refused(format!(
            "scheme `{}` is not allowed (http/https only)",
            url.scheme()
        )));
    }
    // The declared-egress gate runs on the HOST STRING, before any DNS
    // resolution — a denied fetch must not leak data through the query
    // itself. A plugin the admin granted all of the private network is exempt
    // (that grant is the larger, explicit trust); everyone else may only
    // contact what their artifact declares and what the admin listed for it.
    // Deny-by-default.
    let host = url
        .host_str()
        .ok_or_else(|| FetchError::refused("url has no host"))?;
    if !may_name_host(http, private_http_allowed, egress, host) {
        return Err(FetchError::Refused(format!(
            "destination `{host}` is not in the plugin's declared egress allowlist \
             (the plugin `{plugin_name}` declares its reachable hosts in its own \
             manifest; an empty list means no public network access). For a private \
             one, an administrator can add `<the plugin's id>=<host>` to \
             FERROFIN_WASM_PRIVATE_HTTP_ALLOW"
        )));
    }
    // A plugin granted all of the private network is exempt from the
    // private-address policy. For everyone else, listed destinations aside:
    // - an IP literal never reaches a resolver, so it is vetted here;
    // - a hostname is vetted by the vetted client's resolver at connect time;
    // - unless a proxy is configured, which resolves the hostname itself:
    //   then it is vetted here, before sending (and by the proxied client's
    //   resolver at connect, if the proxy settings do not cover the host).
    let literal = host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok();
    if !private_http_allowed
        && let Some(literal) = literal
        && refused(&http.private, host, literal)
    {
        return Err(FetchError::Refused(private_destination(
            host,
            literal,
            plugin_name,
        )));
    }
    let client = match &http.proxied {
        Some(proxied) if !private_http_allowed && literal.is_none() => {
            check_destination(&url, plugin_name, &http.private)?;
            proxied
        }
        Some(_) => &http.open,
        None if private_http_allowed => &http.open,
        None => &http.vetted,
    };
    let method: reqwest::Method = request
        .method
        .parse()
        .map_err(|_| FetchError::Refused(format!("invalid method `{}`", request.method)))?;
    debug!(
        plugin = plugin_name,
        method = %method,
        url = redact_url(url.as_str()),
        "wasm plugin http-fetch"
    );

    let mut builder = client.request(method, url).timeout(call_timeout);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    if let Some(body) = &request.body {
        builder = builder.body(body.clone());
    }
    let response = builder
        .send()
        .map_err(|e| request_failure(e, plugin_name))?;

    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(n, v)| {
            (
                n.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    // Refuse bodies that could not fit in guest memory anyway — an unbounded
    // read here would balloon HOST memory on the guest's behalf.
    let mut body = Vec::new();
    let mut limited = response.take(body_cap_bytes as u64 + 1);
    limited
        .read_to_end(&mut body)
        .map_err(|e| FetchError::Failed(format!("reading response body failed: {e}")))?;
    if body.len() > body_cap_bytes {
        return Err(FetchError::TooLarge(body_cap_bytes));
    }
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

/// Downloads one remote-artwork candidate ON THE PLUGIN'S BEHALF — the
/// guest only names URLs; bytes never enter guest memory. The download runs
/// through the exact same gate and the same clients as `http-fetch`:
/// declared-egress allowlist checked pre-DNS, private-address vetting at
/// connect time, redirects off. `size_cap` bounds the body
/// (`FERROFIN_WASM_IMAGE_DOWNLOAD_MB`) and `timeout` the whole GET
/// (`FERROFIN_WASM_IMAGE_TIMEOUT_SECS`).
///
/// `None` when the server answers that there is no image, as for a built-in
/// provider's: a 403, a 404 or an empty body.
///
/// # Errors
/// [`Refused`](FetchError::Refused) when [`http_fetch`] refuses the address,
/// or for a redirect, which may lead to an undeclared host;
/// [`TooLarge`](FetchError::TooLarge) for a body over the limit; and
/// [`Failed`](FetchError::Failed) for a transport failure, a timeout, or any
/// other error status.
pub fn download_image(
    http: &GuestHttp,
    plugin_name: &str,
    private_http_allowed: bool,
    egress: &EgressPolicy,
    size_cap: usize,
    timeout: std::time::Duration,
    url: &str,
) -> Result<Option<Vec<u8>>, FetchError> {
    let response = fetch(
        http,
        plugin_name,
        size_cap,
        private_http_allowed,
        egress,
        timeout,
        &HttpRequest {
            method: String::from("GET"),
            url: url.to_owned(),
            headers: Vec::new(),
            body: None,
        },
    )?;
    match response.status {
        200..300 if !response.body.is_empty() => Ok(Some(response.body)),
        status @ (200..300 | 403 | 404) => {
            debug!(
                plugin = plugin_name,
                status, "a plugin's artwork address gives no image"
            );
            Ok(None)
        }
        status @ 300..400 => Err(FetchError::Refused(format!(
            "HTTP {status}, and a redirect is not followed"
        ))),
        status => Err(FetchError::Failed(format!(
            "image download returned HTTP {status}"
        ))),
    }
}

/// Executes `query-items` for a guest: filters → `InternalItemsQuery`,
/// entities → the small stable [`ItemSummary`] projection.
///
/// For a user it answers and counts only what that user may open, whatever the
/// filters are; a parent they may not open answers nothing, as a missing one
/// does. The server's scope is its own view.
///
/// The reads are held to `deadline`, the guest call's.
///
/// # Errors
/// Unknown kind names, an unparsable id (an empty user id among them), too long
/// a list, a repository failure, or [`OUT_OF_TIME`] — as the guest-visible
/// error string.
pub fn query_items(
    cx: &Collaborators,
    deadline: std::time::Instant,
    query: &ItemQuery,
) -> Result<ItemPage, String> {
    let internal = filters_of(cx, deadline, query)?;
    let user = viewer(cx, deadline, &query.scope)?;
    let limit = query.limit.unwrap_or(MAX_QUERY_ROWS).min(MAX_QUERY_ROWS);
    let page = Page {
        start: query.start_index as usize,
        limit: limit as usize,
        count: query.count_total,
    };
    let (ids, total) = list_ids(cx, deadline, internal, user.as_ref(), page)?;
    let items = summaries(cx, deadline, user.as_ref(), &ids)?;
    Ok(ItemPage { items, total })
}

/// The user whose view of the library `scope` is, `None` for the server's own.
pub(crate) fn viewer(
    cx: &Collaborators,
    deadline: std::time::Instant,
    scope: &ItemScope,
) -> Result<Option<Arc<UserEntity>>, String> {
    match scope {
        ItemScope::User(raw) => {
            let id = parse_uuid("user-id", raw)?;
            Ok(Some(Arc::new(user_row(cx, deadline, id)?)))
        }
        ItemScope::Server => Ok(None),
    }
}

/// The summaries of `ids`, which `user` is known to open, in their order and
/// each once. The user's watch state and the external ids are read in batches.
pub(crate) fn summaries(
    cx: &Collaborators,
    deadline: std::time::Instant,
    user: Option<&Arc<UserEntity>>,
    ids: &[Uuid],
) -> Result<Vec<ItemSummary>, String> {
    let entities = rows_of(cx, deadline, ids)?;
    let user_data: std::collections::HashMap<_, _> = match user {
        Some(user) => {
            let options = DtoOptions {
                enable_images: false,
                add_current_program: false,
                ..DtoOptions::with_all_fields(false)
            };
            project(cx, deadline, &entities, &options, Some(user))?
                .into_iter()
                .filter_map(|dto| Some((dto.id, dto.user_data?)))
                .collect()
        }
        None => std::collections::HashMap::new(),
    };
    let mut provider_ids = block_on_until(cx, deadline, cx.library.provider_ids_for_items(ids))?
        .map_err(|e| format!("provider id read failed: {e}"))?;

    Ok(entities
        .into_iter()
        .map(|e| {
            let id = Uuid::parse_str(&e.id).unwrap_or_default();
            let providers = provider_ids.remove(&id).unwrap_or_default();
            summarize(&e, user_data.get(&id), providers)
        })
        .collect())
}

/// The filters and the order of `query`, without its scope and its page.
fn filters_of(
    cx: &Collaborators,
    deadline: std::time::Instant,
    query: &ItemQuery,
) -> Result<InternalItemsQuery, String> {
    for (list, len) in [
        ("provider-ids", query.provider_ids.len()),
        ("studios", query.studios.len()),
        ("tags", query.tags.len()),
    ] {
        if len > MAX_FILTER_VALUES {
            return Err(format!("{list} takes at most {MAX_FILTER_VALUES} entries"));
        }
    }
    let mut internal = InternalItemsQuery {
        recursive: query.recursive,
        search_term: query.search_term.clone().filter(|s| !s.is_empty()),
        name: query.name.clone(),
        person: query.person.clone(),
        is_played: query.is_played,
        is_favorite: query.is_favorite,
        is_resumable: query.is_resumable,
        genres: query.genres.clone(),
        tags: query.tags.clone(),
        ..InternalItemsQuery::default()
    };
    for kind in &query.kinds {
        let parsed: BaseItemKind = serde_json::from_value(serde_json::Value::String(kind.clone()))
            .map_err(|_| format!("unknown item kind `{kind}`"))?;
        internal.include_item_types.push(parsed);
    }
    if let Some(parent) = &query.parent_id {
        internal.parent_id = parent
            .parse()
            .map_err(|_| format!("parent-id `{parent}` is not a valid UUID"))?;
        if query.recursive {
            let root = block_on_until(cx, deadline, cx.library.get_user_root_folder())?
                .map_err(|e| format!("item query failed: {e}"))?;
            // Everything is below the libraries' root, though no item is
            // stored so (upstream's `Folder.QueryRecursive` sets no parent).
            if root.is_some_and(|root| root.id.parse() == Ok(internal.parent_id)) {
                internal.parent_id = Uuid::nil();
            }
        }
    }
    if !query.provider_ids.is_empty() {
        let mut wanted = std::collections::HashMap::<_, Vec<_>>::new();
        for (provider, id) in &query.provider_ids {
            wanted.entry(provider.clone()).or_default().push(id.clone());
        }
        internal.has_any_provider_ids = Some(wanted);
    }
    if !query.studios.is_empty() {
        let studios = cx
            .library
            .get_named_item_ids(BaseItemKind::Studio, &query.studios);
        internal.studio_ids = block_on_until(cx, deadline, studios)?
            .map_err(|e| format!("studio lookup failed: {e}"))?
            .into_iter()
            // An unknown studio has no items; left out, it would be no filter.
            .map(Option::unwrap_or_default)
            .collect();
    }
    for id in &query.ids {
        internal.item_ids.push(
            id.parse()
                .map_err(|_| format!("item id `{id}` is not a valid UUID"))?,
        );
    }
    if let Some(sort) = query.sort_by.as_deref().filter(|s| !s.is_empty()) {
        let key = parse_sort_by(sort)?;
        let order = if query.sort_descending {
            ferrofin_model::dto::SortOrder::Descending
        } else {
            ferrofin_model::dto::SortOrder::Ascending
        };
        internal.order_by = vec![(key, order)];
    }
    Ok(internal)
}

/// The rows of `ids`, in their order.
pub(crate) fn rows_of(
    cx: &Collaborators,
    deadline: std::time::Instant,
    ids: &[Uuid],
) -> Result<Vec<BaseItemEntity>, String> {
    // A query for no ids would answer the whole library.
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Without the user, for whom the query would merge copies of a title.
    let query = InternalItemsQuery {
        item_ids: ids.to_vec(),
        include_owned_items: true,
        ..InternalItemsQuery::default()
    };
    let mut rows = block_on_until(cx, deadline, cx.library.get_item_list(&query))?
        .map_err(|e| format!("item query failed: {e}"))?;
    let places: std::collections::HashMap<Uuid, usize> =
        ids.iter().enumerate().map(|(at, id)| (*id, at)).collect();
    rows.sort_by_key(|row| {
        let id = Uuid::parse_str(&row.id).unwrap_or_default();
        places.get(&id).copied()
    });
    Ok(rows)
}

/// What the HTTP API answers `user` about `rows`, which they are known to open:
/// watched on any version is watched on the video, and a series is once every
/// episode is. Read in batches, but for a folder with nothing to count in it
/// (a season of missing episodes), which is counted by itself as in
/// `GET /Items`.
pub(crate) fn project(
    cx: &Collaborators,
    deadline: std::time::Instant,
    rows: &[BaseItemEntity],
    options: &DtoOptions,
    user: Option<&UserEntity>,
) -> Result<Vec<ferrofin_model::dto::BaseItemDto>, String> {
    let dtos = cx.dto.get_base_item_dtos(rows, options, user, None, true);
    block_on_until(cx, deadline, dtos)?.map_err(|e| format!("item read failed: {e}"))
}

/// The stored row of the user `id`.
pub(crate) fn user_row(
    cx: &Collaborators,
    deadline: std::time::Instant,
    id: Uuid,
) -> Result<UserEntity, String> {
    block_on_until(cx, deadline, cx.users.get_user_by_id(id))?
        .map_err(|e| format!("user lookup failed: {e}"))?
        .ok_or_else(|| format!("no such user {id}"))
}

/// The part of a listing a guest asks for.
#[derive(Clone, Copy)]
struct Page {
    /// How many items to skip.
    start: usize,
    /// How many to answer at most.
    limit: usize,
    /// Whether to count the whole listing.
    count: bool,
}

/// The ids on `page` of what `query` lists, and how many it lists in all when
/// the page asks. Mostly no more are listed than the page needs, so what ties
/// comes by id: each page is a listing of another length.
///
/// For a user, a page is cut only from ids they are known to open. The
/// repository keeps to their libraries only while neither ids nor a parent
/// narrow the query, a container's members may be in any library, and an
/// episode may be rated below its series, so each id is checked. One they may
/// not open is taken out of the query, which then lists another copy of its
/// title if there is one.
///
/// shortcut: a page checks every match before it again, and a counted one every
/// match; remember the listing between pages if plugins page very large
/// libraries for a user.
fn list_ids(
    cx: &Collaborators,
    deadline: std::time::Instant,
    mut query: InternalItemsQuery,
    user: Option<&Arc<UserEntity>>,
    page: Page,
) -> Result<(Vec<Uuid>, Option<u32>), String> {
    let failed = |e| format!("item query failed: {e}");
    // Named ids and a container's members come from any library: a hidden copy
    // of a title far down the list may stand for one that belongs further up.
    let mut any_library = false;
    if let Some(user) = user {
        query.set_user(Arc::clone(user));
        any_library = !query.item_ids.is_empty();
        if !query.parent_id.is_nil() {
            let parent = cx
                .library
                .get_item_by_id_for_user(query.parent_id, Some(user));
            let Some(parent) = block_on_until(cx, deadline, parent)?.map_err(failed)? else {
                return Ok((Vec::new(), page.count.then_some(0)));
            };
            any_library |= matches!(
                BaseItemKind::from_stored_type_name(&parent.type_),
                Some(BaseItemKind::BoxSet | BaseItemKind::Playlist)
            );
        }
    }
    query.ties_by_id = true;
    let mut open = std::collections::HashSet::new();
    let mut checked = if page.count || any_library {
        usize::MAX
    } else {
        page.start.saturating_add(page.limit)
    };
    loop {
        query.limit = i32::try_from(checked).ok();
        let ids = block_on_until(cx, deadline, cx.library.get_item_ids(&query))?.map_err(failed)?;
        let mut hidden = Vec::new();
        if let Some(user) = user {
            hidden.extend(ids.iter().filter(|id| !open.contains(*id)));
            for batch in hidden.chunks(MAX_QUERY_ROWS as usize) {
                let visible = cx.library.get_visible_item_ids(batch, user);
                open.extend(block_on_until(cx, deadline, visible)?.map_err(failed)?);
            }
            hidden.retain(|id| !open.contains(id));
        }
        if hidden.is_empty() {
            let total = u32::try_from(ids.len()).unwrap_or(u32::MAX);
            let ids = ids.into_iter().skip(page.start).take(page.limit);
            return Ok((ids.collect(), page.count.then_some(total)));
        }
        query.exclude_item_ids.extend(hidden);
        // Not one more each time, should many hidden ones come first.
        checked = checked.saturating_add(MAX_QUERY_ROWS as usize);
    }
}

/// Maps a WIT `sort-by` string onto the repository sort key.
fn parse_sort_by(sort: &str) -> Result<ferrofin_model::live_tv::ItemSortBy, String> {
    use ferrofin_model::live_tv::ItemSortBy;
    Ok(match sort {
        "SortName" => ItemSortBy::SortName,
        "DateCreated" => ItemSortBy::DateCreated,
        "DatePlayed" => ItemSortBy::DatePlayed,
        "PremiereDate" => ItemSortBy::PremiereDate,
        "CommunityRating" => ItemSortBy::CommunityRating,
        "Random" => ItemSortBy::Random,
        other => return Err(format!("unknown sort-by `{other}`")),
    })
}

/// Splits a stored pipe-delimited multi-value column, dropping empties.
fn split_multi(stored: Option<&str>) -> Vec<String> {
    stored
        .into_iter()
        .flat_map(|s| s.split('|').filter(|p| !p.is_empty()))
        .map(str::to_owned)
        .collect()
}

/// Projects one entity (+ optional per-user data and its external ids) into
/// the WIT summary.
pub(crate) fn summarize(
    e: &ferrofin_db::entities::base_items::BaseItemEntity,
    user_data: Option<&ferrofin_model::dto::UserItemDataDto>,
    mut provider_ids: Vec<(String, String)>,
) -> ItemSummary {
    provider_ids.sort();
    ItemSummary {
        id: Uuid::parse_str(&e.id).map_or_else(|_| e.id.clone(), |u| u.to_string()),
        name: e.name.clone().unwrap_or_default(),
        kind: ferrofin_model::data::BaseItemKind::from_stored_type_name(&e.type_)
            .map_or_else(|| e.type_.clone(), |k| format!("{k:?}")),
        path: e.path.clone(),
        parent_id: e
            .parent_id
            .as_deref()
            .and_then(|p| Uuid::parse_str(p).ok())
            .map(|u| u.to_string()),
        run_time_ticks: e.run_time_ticks,
        genres: split_multi(e.genres.as_deref()),
        premiere_date: e.premiere_date.map(|d| d.to_rfc3339()),
        date_created: e.date_created.map(|d| d.to_rfc3339()),
        community_rating: e.community_rating,
        production_year: e.production_year.and_then(|y| i32::try_from(y).ok()),
        is_folder: e.is_folder,
        played: user_data.map(|u| u.played),
        is_favorite: user_data.map(|u| u.is_favorite),
        playback_position_ticks: user_data.map(|u| u.playback_position_ticks),
        play_count: user_data.map(|u| u.play_count),
        last_played_date: user_data
            .and_then(|u| u.last_played_date)
            .map(|d| d.to_rfc3339()),
        likes: user_data.and_then(|u| u.likes),
        artists: split_multi(e.artists.as_deref()),
        album_artists: split_multi(e.album_artists.as_deref()),
        album: e.album.clone(),
        index_number: e.index_number.and_then(|n| i32::try_from(n).ok()),
        index_number_end: index_number_end(e),
        parent_index_number: e.parent_index_number.and_then(|n| i32::try_from(n).ok()),
        tags: split_multi(e.tags.as_deref()),
        provider_ids,
        media_type: e.media_type.clone(),
        overview: e.overview.clone(),
        tagline: e.tagline.clone(),
        official_rating: e.official_rating.clone(),
        critic_rating: e.critic_rating,
        original_title: e.original_title.clone(),
        sort_name: e.sort_name.clone(),
        studios: split_multi(e.studios.as_deref()),
        series_id: canonical_id(e.series_id.as_deref()),
        series_name: e.series_name.clone(),
        season_id: canonical_id(e.season_id.as_deref()),
        season_name: e.season_name.clone(),
        episode_title: e.episode_title.clone(),
        is_missing: e.is_virtual_item,
    }
}

/// A stored id column as its canonical UUID string.
fn canonical_id(stored: Option<&str>) -> Option<String> {
    Uuid::parse_str(stored?).ok().map(|id| id.to_string())
}

/// The last number of an episode file that holds several, which is stored
/// among the row's `Data`.
fn index_number_end(e: &BaseItemEntity) -> Option<i32> {
    // Only an episode has one, and parsing `Data` is the cost here.
    if BaseItemKind::from_stored_type_name(&e.type_) != Some(BaseItemKind::Episode) {
        return None;
    }
    let data: serde_json::Value = serde_json::from_str(e.data.as_deref()?).ok()?;
    i32::try_from(data.get("IndexNumberEnd")?.as_i64()?).ok()
}

/// The most items one `item-details` call answers for.
pub(crate) const ITEM_DETAILS_MAX: usize = 100;

/// Executes `item-details` for a guest, as the user `user_id` sees the items,
/// who must be known to open them. The reads are batches for all of `ids`, held
/// to `deadline`, the guest call's.
///
/// # Errors
/// An id that is no item, an unknown user, a manager failure, or
/// [`OUT_OF_TIME`], as the guest-visible string.
pub fn item_details(
    cx: &Collaborators,
    deadline: std::time::Instant,
    user_id: Option<&str>,
    ids: &[String],
) -> Result<Vec<ItemDetail>, String> {
    let ids = ids
        .iter()
        .map(|id| parse_uuid("item-id", id))
        .collect::<Result<Vec<_>, _>>()?;
    let user = user_id
        .map(|raw| user_row(cx, deadline, parse_uuid("user-id", raw)?))
        .transpose()?;
    let rows = rows_of(cx, deadline, &ids)?;
    let options = DtoOptions {
        fields: vec![
            ItemFields::People,
            ItemFields::MediaSources,
            ItemFields::Chapters,
        ],
        enable_user_data: false,
        add_current_program: false,
        ..DtoOptions::with_all_fields(false)
    };
    let dtos = project(cx, deadline, &rows, &options, user.as_ref())?;
    let details: std::collections::HashMap<Uuid, ItemDetail> = dtos
        .into_iter()
        .map(|dto| (dto.id, details_of(dto)))
        .collect();
    ids.iter()
        .map(|id| {
            details
                .get(id)
                .cloned()
                .ok_or_else(|| format!("no such library item {id}"))
        })
        .collect()
}

/// Projects an item onto the WIT details, leaving out every path.
fn details_of(dto: ferrofin_model::dto::BaseItemDto) -> ItemDetail {
    let mut image_tags: Vec<(String, String)> = dto
        .image_tags
        .unwrap_or_default()
        .into_iter()
        .map(|(kind, tag)| (kind.json_name().into_owned(), tag))
        .collect();
    let backdrops = dto.backdrop_image_tags.unwrap_or_default().into_iter();
    image_tags.extend(backdrops.map(|tag| ("Backdrop".to_owned(), tag)));
    // By type alone: the backdrops stay in their order.
    image_tags.sort_by(|a, b| a.0.cmp(&b.0));
    ItemDetail {
        id: dto.id.to_string(),
        people: dto
            .people
            .unwrap_or_default()
            .into_iter()
            .map(|person| ItemPerson {
                name: person.name.unwrap_or_default(),
                role: person.role.filter(|role| !role.is_empty()),
                kind: person.type_.json_name().into_owned(),
            })
            .collect(),
        image_tags,
        versions: dto
            .media_sources
            .unwrap_or_default()
            .into_iter()
            .map(|source| ItemVersion {
                container: source.container,
                size: source.size,
                bitrate: source.bitrate,
                streams: source.media_streams.into_iter().map(stream_of).collect(),
            })
            .collect(),
        chapters: dto
            .chapters
            .unwrap_or_default()
            .into_iter()
            .map(|chapter| ItemChapter {
                name: chapter.name,
                start_ticks: chapter.start_position_ticks,
                image_tag: chapter.image_tag,
            })
            .collect(),
    }
}

/// Projects one stream of a file onto the WIT one.
fn stream_of(stream: ferrofin_model::entities_media::MediaStream) -> ItemStream {
    let is_video = stream.stream_type == MediaStreamType::Video;
    let is_audio = stream.stream_type == MediaStreamType::Audio;
    ItemStream {
        kind: stream.stream_type.json_name().into_owned(),
        width: stream.width,
        height: stream.height,
        video_range: is_video.then(|| stream.video_range_type().json_name().into_owned()),
        channels: stream.channels,
        audio_profile: stream.profile.filter(|_| is_audio),
        codec: stream.codec,
        language: stream.language,
    }
}

/// Executes `next-up` for a guest: the user's next episodes, in order.
///
/// The reads are held to `deadline`, the guest call's.
///
/// # Errors
/// Invalid user id, a manager failure, or [`OUT_OF_TIME`] — as the
/// guest-visible string.
pub fn next_up(
    cx: &Collaborators,
    deadline: std::time::Instant,
    user_id: &str,
    limit: u32,
) -> Result<Vec<ItemSummary>, String> {
    let uid: Uuid = user_id
        .parse()
        .map_err(|_| format!("user-id `{user_id}` is not a valid UUID"))?;
    let query = ferrofin_traits::tv::NextUpQuery {
        user_id: uid,
        limit: Some(i32::try_from(limit.min(MAX_QUERY_ROWS)).unwrap_or(i32::MAX)),
        ..Default::default()
    };
    let result = block_on_until(
        cx,
        deadline,
        cx.tv
            .get_next_up(&query, &ferrofin_traits::options::DtoOptions::default()),
    )?
    .map_err(|e| format!("next-up failed: {e}"))?;
    // The NextUp trait returns wire DTOs; re-fetch the entities by id so the
    // projection stays entity-based (one code path for summaries).
    let ids: Vec<String> = result.items.iter().map(|d| d.id.to_string()).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ordered = query_items(
        cx,
        deadline,
        &ItemQuery {
            scope: ItemScope::User(uid.to_string()),
            kinds: Vec::new(),
            parent_id: None,
            recursive: false,
            search_term: None,
            name: None,
            provider_ids: Vec::new(),
            studios: Vec::new(),
            tags: Vec::new(),
            person: None,
            limit: None,
            start_index: 0,
            count_total: false,
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            genres: Vec::new(),
            sort_by: None,
            sort_descending: false,
            ids: ids.clone(),
        },
    )?;
    // Restore NextUp's ordering (the id-fetch does not preserve it).
    let by_id: std::collections::HashMap<String, ItemSummary> = ordered
        .items
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();
    Ok(ids.iter().filter_map(|id| by_id.get(id).cloned()).collect())
}

/// Host-only result of a validated producer write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentWriteOutcome {
    /// Producer output and served projection were persisted.
    Written,
    /// Live library or plugin policy suppressed output; analyzers must retain the item.
    PolicySkipped,
}

/// Executes `write-media-segments` for a guest: replaces the segments this
/// plugin previously wrote for the item (its provider id scopes the delete),
/// leaving other providers' and user-authored segments alone.
///
/// # Errors
/// An unparsable item id, an unknown segment type, an invalid tick range,
/// or a persistence failure — as the guest-visible error string.
pub fn write_media_segments(
    cx: &Collaborators,
    provider_id: &str,
    item_id: &str,
    segments: &[MediaSegment],
) -> Result<(), String> {
    write_media_segments_using_provider(cx, provider_id, provider_id, None, item_id, segments)
        .map(|_| ())
}

/// Persist output from the authenticated loaded guest and register its real identity.
/// A task-only producer is advertised only after a successful output write.
///
/// # Errors
/// The same validation/persistence errors as `write_media_segments`, plus plugin state/cache errors.
pub fn write_media_segments_from_plugin(
    cx: &Collaborators,
    provider_name: &str,
    provider_id: &str,
    state_path: Option<&Path>,
    item_id: &str,
    segments: &[MediaSegment],
) -> Result<SegmentWriteOutcome, String> {
    write_media_segments_using_provider(
        cx,
        provider_name,
        provider_id,
        state_path,
        item_id,
        segments,
    )
}

/// Playable kinds accepted by task-only segment producers without analyzer targets.
#[must_use]
pub(crate) fn segment_item_kinds() -> Vec<ferrofin_model::data::BaseItemKind> {
    use ferrofin_model::data::BaseItemKind;
    vec![
        BaseItemKind::Video,
        BaseItemKind::Movie,
        BaseItemKind::Episode,
        BaseItemKind::MusicVideo,
        BaseItemKind::Trailer,
        BaseItemKind::Audio,
        BaseItemKind::AudioBook,
    ]
}

fn write_media_segments_using_provider(
    cx: &Collaborators,
    provider_name: &str,
    provider_id: &str,
    state_path: Option<&Path>,
    item_id: &str,
    segments: &[MediaSegment],
) -> Result<SegmentWriteOutcome, String> {
    let item: Uuid = item_id
        .parse()
        .map_err(|_| format!("item-id `{item_id}` is not a valid UUID"))?;
    if segments.len() > ENTRIES_MAX {
        return Err(format!("at most {ENTRIES_MAX} segments for an item"));
    }
    let mut parsed = Vec::with_capacity(segments.len());
    for segment in segments {
        let type_ = parse_segment_type(&segment.segment_type)?;
        if segment.start_ticks < 0 || segment.end_ticks <= segment.start_ticks {
            return Err(format!(
                "invalid segment range [{}, {})",
                segment.start_ticks, segment.end_ticks
            ));
        }
        parsed.push(MediaSegmentDto {
            id: Uuid::new_v4(),
            item_id: item,
            type_,
            start_ticks: segment.start_ticks,
            end_ticks: segment.end_ticks,
        });
    }

    cx.handle.block_on(async {
        if !cx
            .media_segments
            .is_provider_enabled(item, provider_name)
            .await
            .map_err(|error| format!("media-segment library policy: {error}"))?
        {
            return Ok(SegmentWriteOutcome::PolicySkipped);
        }
        let producer = if let Some(state_path) = state_path {
            let id: Uuid = provider_id
                .strip_prefix("wasm:")
                .ok_or("invalid loaded producer namespace")?
                .parse()
                .map_err(|_| "invalid loaded producer id")?;
            if !cx
                .plugins
                .get_plugin(id)
                .await
                .map_err(|error| error.to_string())?
                .is_some_and(|plugin| plugin.enabled)
            {
                return Ok(SegmentWriteOutcome::PolicySkipped);
            }
            Some(std::sync::Arc::new(
                ferrofin_providers::cached_media_segment_provider::CachedMediaSegmentProvider::new(
                    provider_name.to_owned(),
                    id,
                    std::sync::Arc::clone(&cx.plugins),
                    segment_item_kinds(),
                    state_path.with_file_name(format!("{id}.segments")),
                )
                .with_legacy_ids(vec![provider_id.to_owned()]),
            ))
        } else {
            None
        };
        if let Some(producer) = producer {
            cx.media_segments
                .replace_loaded_producer_segments(item, producer, &parsed)
                .await
                .map_err(|error| format!("persisting producer output failed: {error}"))?;
        } else {
            cx.media_segments
                .replace_producer_segments(item, provider_id, None, &parsed)
                .await
                .map_err(|error| format!("writing segments failed: {error}"))?;
        }
        Ok(SegmentWriteOutcome::Written)
    })
}

/// Parses the WIT `segment-type` name into the model enum (strict names,
/// matching the API's serde spelling).
fn parse_segment_type(name: &str) -> Result<MediaSegmentType, String> {
    match name {
        "Intro" => Ok(MediaSegmentType::Intro),
        "Outro" => Ok(MediaSegmentType::Outro),
        "Recap" => Ok(MediaSegmentType::Recap),
        "Preview" => Ok(MediaSegmentType::Preview),
        "Commercial" => Ok(MediaSegmentType::Commercial),
        other => Err(format!(
            "unknown segment-type `{other}` (expected Intro/Outro/Recap/Preview/Commercial)"
        )),
    }
}

/// Analysis caps — hardcoded abuse guards (PLAN_MEDIA_ANALYSIS_CAPABILITY):
/// longest audio window per call, in seconds.
const AUDIO_WINDOW_MAX_SECS: f64 = 60.0;
/// Most frames per `extract-frames` call.
const FRAMES_PER_CALL_MAX: usize = 16;
/// Longest output edge for a sampled frame, in pixels.
const FRAME_DIMENSION_MAX: u32 = 320;

/// Resolves a guest-named library item to its filesystem path — the ONLY
/// way media bytes are ever addressed (a guest never supplies paths).
fn resolve_media_path(
    cx: &Collaborators,
    deadline: std::time::Instant,
    item_id: &str,
) -> Result<String, String> {
    let id: Uuid = item_id
        .parse()
        .map_err(|_| format!("item-id `{item_id}` is not a valid UUID"))?;
    let entity = block_on_until(cx, deadline, cx.library.get_item_by_id(id))?
        .map_err(|e| format!("item lookup failed: {e}"))?
        .ok_or_else(|| format!("no such library item {id}"))?;
    let path = entity
        .path
        .filter(|p| !p.is_empty())
        .ok_or_else(|| format!("item {id} has no media path"))?;
    Ok(path)
}

/// Executes `media-info` for a guest.
///
/// The reads are held to `deadline`, the guest call's.
///
/// # Errors
/// Unknown/pathless item, repository failure, or [`OUT_OF_TIME`], as the
/// guest-visible string.
pub fn media_info(
    cx: &Collaborators,
    deadline: std::time::Instant,
    item_id: &str,
) -> Result<crate::bindings::types::MediaTechnicalInfo, String> {
    let id: Uuid = item_id
        .parse()
        .map_err(|_| format!("item-id `{item_id}` is not a valid UUID"))?;
    let entity = block_on_until(cx, deadline, cx.library.get_item_by_id(id))?
        .map_err(|e| format!("item lookup failed: {e}"))?
        .ok_or_else(|| format!("no such library item {id}"))?;
    let streams = block_on_until(
        cx,
        deadline,
        cx.media_streams
            .get_media_streams(&ferrofin_traits::persistence::MediaStreamQuery {
                item_id: id,
                stream_type: None,
                index: None,
            }),
    )?
    .map_err(|e| format!("stream lookup failed: {e}"))?;
    // Stream-type discriminants per the DB mapping: 0 = Audio, 1 = Video.
    Ok(crate::bindings::types::MediaTechnicalInfo {
        duration_ticks: entity.run_time_ticks.unwrap_or(0),
        has_audio: streams.iter().any(|s| s.stream_type == 0),
        has_video: streams.iter().any(|s| s.stream_type == 1),
        container: entity
            .path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).extension())
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_lowercase(),
    })
}

/// Executes `extract-audio` for a guest: caps the window, clamps the spec,
/// resolves the item, and decodes under the global analysis budget.
///
/// The permit wait and the decode are held to `deadline`, the guest call's.
///
/// # Errors
/// Cap violations, unknown items, decode failures, or [`OUT_OF_TIME`].
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)] // tick↔second conversions: values are bounded (≤60 s windows) long before
// any cast, so precision/truncation cannot bite.
pub fn extract_audio(
    cx: &Collaborators,
    deadline: std::time::Instant,
    memory_limit_bytes: usize,
    window: &crate::bindings::types::AudioWindow,
) -> Result<crate::bindings::types::AudioChunk, String> {
    let duration_secs = window.duration_ticks as f64 / TICKS_PER_SECOND_F64;
    if !(0.0..=AUDIO_WINDOW_MAX_SECS).contains(&duration_secs) || duration_secs == 0.0 {
        return Err(format!(
            "audio window must be 0..{AUDIO_WINDOW_MAX_SECS} seconds (got {duration_secs:.1})"
        ));
    }
    let spec = ferrofin_traits::media_analysis::AudioSpec {
        sample_rate: window.spec.sample_rate.clamp(8_000, 48_000),
        channels: window.spec.channels.clamp(1, 2),
    };
    // Refuse windows whose decoded size cannot fit the byte budget (a
    // quarter of the plugin's memory limit) BEFORE decoding anything.
    let bytes_cap = memory_limit_bytes / 4;
    let decoded_bytes =
        (duration_secs * f64::from(spec.sample_rate) * f64::from(spec.channels) * 2.0) as usize;
    if decoded_bytes > bytes_cap {
        return Err(format!(
            "decoded window (~{decoded_bytes} bytes) exceeds the plugin's analysis budget ({bytes_cap} bytes) — request a shorter window or lower rate"
        ));
    }
    let path = resolve_media_path(cx, deadline, &window.item_id)?;
    let start_secs = (window.start_ticks.max(0)) as f64 / TICKS_PER_SECOND_F64;
    let samples = block_on_until(cx, deadline, async {
        let _permit = cx.analysis.acquire().await;
        cx.extractor
            .extract_audio(&path, start_secs, duration_secs, spec)
            .await
    })?
    .map_err(|e| format!("audio extraction failed: {e}"))?;
    Ok(crate::bindings::types::AudioChunk {
        spec: crate::bindings::types::AudioSpec {
            sample_rate: spec.sample_rate,
            channels: spec.channels,
        },
        start_ticks: window.start_ticks,
        samples,
    })
}

/// Executes `extract-frames` for a guest. The permit wait and the decode
/// are held to `deadline`, the guest call's.
///
/// # Errors
/// Cap violations, unknown items, decode failures, or [`OUT_OF_TIME`].
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
// tick↔second conversions on bounded timestamps.
pub fn extract_frames(
    cx: &Collaborators,
    deadline: std::time::Instant,
    request: &crate::bindings::types::FrameRequest,
) -> Result<Vec<crate::bindings::types::VideoFrame>, String> {
    if request.timestamps_ticks.is_empty() {
        return Ok(Vec::new());
    }
    if request.timestamps_ticks.len() > FRAMES_PER_CALL_MAX {
        return Err(format!(
            "at most {FRAMES_PER_CALL_MAX} frames per call (got {})",
            request.timestamps_ticks.len()
        ));
    }
    let max_dimension = request.max_dimension.clamp(16, FRAME_DIMENSION_MAX);
    let jpeg = matches!(request.format, crate::bindings::types::FrameFormat::Jpeg);
    let path = resolve_media_path(cx, deadline, &request.item_id)?;
    let timestamps: Vec<f64> = request
        .timestamps_ticks
        .iter()
        .map(|t| (*t).max(0) as f64 / TICKS_PER_SECOND_F64)
        .collect();
    let frames = block_on_until(cx, deadline, async {
        let _permit = cx.analysis.acquire().await;
        cx.extractor
            .extract_frames(&path, &timestamps, max_dimension, jpeg)
            .await
    })?
    .map_err(|e| format!("frame extraction failed: {e}"))?;
    Ok(frames
        .into_iter()
        .map(|f| crate::bindings::types::VideoFrame {
            ticks: (f.seconds * TICKS_PER_SECOND_F64) as i64,
            width: f.width,
            height: f.height,
            format: if f.jpeg {
                crate::bindings::types::FrameFormat::Jpeg
            } else {
                crate::bindings::types::FrameFormat::Gray8
            },
            data: f.data,
        })
        .collect())
}

/// Executes `extract-subtitle-track`. `size_cap` bounds the extracted
/// track (`FERROFIN_WASM_SUBTITLE_EXTRACT_MB`); the permit wait and the
/// decode are held to `deadline`, the guest call's.
///
/// # Errors
/// Unknown item, decode failure, an over-cap track, or [`OUT_OF_TIME`].
pub fn extract_subtitle_track(
    cx: &Collaborators,
    deadline: std::time::Instant,
    size_cap: usize,
    item_id: &str,
    stream_index: u32,
) -> Result<Vec<u8>, String> {
    let path = resolve_media_path(cx, deadline, item_id)?;
    let bytes = block_on_until(cx, deadline, async {
        let _permit = cx.analysis.acquire().await;
        cx.extractor.extract_subtitle(&path, stream_index).await
    })?
    .map_err(|e| format!("subtitle extraction failed: {e}"))?;
    if bytes.len() > size_cap {
        return Err(format!("extracted track exceeds the {size_cap}-byte cap"));
    }
    Ok(bytes)
}

/// The plugin key/value state caps — hardcoded abuse guards in the
/// manifest-cap tradition (state is for settings/cursors, not blobs).
const STATE_KEY_MAX: usize = 256;
/// Max bytes for one state value.
const STATE_VALUE_MAX: usize = 1024 * 1024;
/// Default max total logical bytes (keys + values) for one plugin's
/// state (`FERROFIN_WASM_STATE_LIMIT_MB` overrides).
pub const STATE_TOTAL_DEFAULT: usize = 8 * 1024 * 1024;

/// Hex-encodes a state value (values are stored as hex strings — a JSON
/// `Vec<u8>` would serialize as a number array, ~4× the logical size).
fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Decodes a hex-encoded state value (`None` on malformed input).
fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Reads a plugin's state map from disk, with the CRC-32 of the bytes it
/// was parsed from; `None` when the file is missing, unreadable or corrupt,
/// which READS treat as empty. Writes go through [`read_state_for_write`]
/// instead.
fn read_state(path: &std::path::Path) -> Option<(std::collections::BTreeMap<String, String>, u32)> {
    let bytes = std::fs::read(path).ok()?;
    let map = serde_json::from_slice(&bytes).ok()?;
    Some((map, crc32fast::hash(&bytes)))
}

/// Reads the state map for a WRITE: only a genuinely-absent file may read
/// as empty — any other failure (permissions, fd exhaustion, torn write)
/// must ERROR, or a transient fault would silently wipe the plugin's
/// state on the rewrite and report success. `kept`, the map last read
/// from or written to the file, stands in for parsing it while the file
/// holds the bytes that map came from.
fn read_state_for_write(
    path: &std::path::Path,
    kept: Option<KeptState>,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    match std::fs::read(path) {
        Ok(bytes) => {
            if let Some(kept) = kept
                && kept.crc == crc32fast::hash(&bytes)
            {
                return Ok(kept.map);
            }
            // A kept map that did not match was dropped with the `if let`,
            // so it and the parsed one are never held at once.
            serde_json::from_slice(&bytes)
                .map_err(|e| format!("plugin state file is corrupt; refusing to overwrite: {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(std::collections::BTreeMap::new()),
        Err(e) => Err(format!("reading plugin state: {e}")),
    }
}

/// Executes `get-state` for a guest. A missing or corrupt state file reads
/// as empty. The parsed map is kept between calls and used while the file's
/// length, modified time and (on unix) inode are unchanged, so polling a key
/// costs a `stat`, not a read and parse of the whole file.
#[must_use]
pub fn get_state(path: Option<&std::path::Path>, key: &str) -> Option<Vec<u8>> {
    let path = path?;
    let slot = state_slot(path);
    let mut kept = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(stamp) = state_stamp(path) else {
        // Missing (an uninstall removes it), or no modified time to check a
        // kept map against: read it and keep nothing.
        *kept = None;
        return from_hex(read_state(path)?.0.get(key)?);
    };
    if kept.as_ref().is_none_or(|old| old.stamp != stamp) {
        // Drop the stale map first, so it and the new one are never held at
        // once. An unreadable or corrupt file is not kept: it reads as empty
        // now and is read again next time.
        *kept = None;
        *kept = read_state(path).map(|(map, crc)| KeptState { stamp, crc, map });
    }
    from_hex(kept.as_ref()?.map.get(key)?)
}

/// Executes `set-state` for a guest: `None` deletes; writes are atomic
/// (a temporary file of their own, renamed in), serialised with another
/// server on the same data directory (a lock file), and capped
/// (key/value/total).
///
/// # Errors
/// Cap violations or I/O failures, as the guest-visible string.
pub fn set_state(
    path: Option<&std::path::Path>,
    key: &str,
    value: Option<Vec<u8>>,
) -> Result<(), String> {
    set_state_capped(path, key, value, STATE_TOTAL_DEFAULT)
}

/// The stamp of the state file at `path`, without its change time (a write
/// stamps its temporary file before the rename, which moves it): what
/// [`get_state`] checks a kept map against before using it. `None` when the
/// file is missing or has no modified time.
///
/// A write made here replaces the kept map itself ([`set_state_capped`]), so
/// the stamp only has to notice the file changing elsewhere: a backup restore
/// rewrites it, an uninstall removes it, and while a rolling update runs two
/// servers the other one's `set-state` renames a new file over it, which the
/// inode tells apart even inside one modified-time tick.
fn state_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    meta.modified().is_ok().then(|| FileStamp::of(&meta))
}

/// A state map as read from, or last written to, the file with `stamp`.
struct KeptState {
    stamp: FileStamp,
    /// The CRC-32 of the file bytes `map` was parsed from or serialised to.
    /// A write builds on `map` only while the file's bytes have this CRC (an
    /// equal CRC is taken as equal bytes), so it still sees a change the
    /// stamp cannot show.
    crc: u32,
    map: std::collections::BTreeMap<String, String>,
}

/// One state file's lock, taken by its reads and writes alike, guarding the
/// map last read or written there.
type StateSlot = Arc<std::sync::Mutex<Option<KeptState>>>;

type StateSlots = std::collections::HashMap<std::path::PathBuf, StateSlot>;

/// The slot for the state file at `path`. Slots live as long as the
/// process, one per state path (one per plugin), so each plugin keeps about
/// the size of its state file in memory, plus per-entry overhead; a removed
/// plugin's map stays until the process exits or its path is read again.
/// Reads take the slot's lock too: a read racing a write cannot keep the
/// older map after the write replaced it, which the stamp alone cannot tell
/// apart when both files have the same length, modified time and inode (a
/// freed inode number can be reused).
fn state_slot(path: &Path) -> StateSlot {
    static SLOTS: std::sync::OnceLock<std::sync::Mutex<StateSlots>> = std::sync::OnceLock::new();
    let mut slots = SLOTS
        .get_or_init(|| std::sync::Mutex::new(StateSlots::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(slot) = slots.get(path) {
        return Arc::clone(slot);
    }
    let slot = StateSlot::default();
    slots.insert(path.to_path_buf(), Arc::clone(&slot));
    slot
}

/// The hold a write to the state file of the plugin `plugin_id` needs
/// ([`PluginManager::hold_plugin_files`]).
///
/// # Errors
/// The plugin was uninstalled, as the guest-visible string: a write would put
/// back the file the uninstall removes.
pub(crate) fn hold_files<'a>(
    plugins: &'a dyn PluginManager,
    plugin_id: &str,
) -> Result<PluginFilesHold<'a>, String> {
    plugins
        .hold_plugin_files(parse_uuid("plugin id", plugin_id)?)
        .ok_or_else(|| "the plugin was uninstalled".to_owned())
}

/// [`set_state`] with an explicit total cap (the host passes the
/// operator-configured limit; the default wrapper serves tests/tools). A
/// caller that can run once the plugins are loaded takes `hold_files` first.
///
/// # Errors
/// Cap violations or I/O failures, as the guest-visible string.
pub fn set_state_capped(
    path: Option<&std::path::Path>,
    key: &str,
    value: Option<Vec<u8>>,
    total_cap: usize,
) -> Result<(), String> {
    let path = path.ok_or("state is not available in this context")?;
    let slot = state_slot(path);
    let mut kept = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The slot serialises this process's writers; the lock file, another
    // server's on the same data directory too (a rolling update runs two).
    let _other_servers = lock_state_file(path);
    let map = state_after_set(path, &mut kept, key, value, total_cap)?;
    let bytes = serde_json::to_vec(&map).map_err(|e| format!("serialize state: {e}"))?;
    let crc = crc32fast::hash(&bytes);
    let mut written = None;
    // A temporary file of this write's own, renamed over the state file.
    ferrofin_util::file_helper::atomic_write_with(path, |file| {
        use std::io::Write as _;
        file.write_all(&bytes)?;
        // Stamped before the rename, which keeps length, modified time and
        // inode: the stamp is this write's file even if a server without the
        // lock file (an older version) renames its own over it straight after.
        written = file.metadata().ok();
        Ok(())
    })
    .map_err(|e| format!("write state: {e}"))?;
    // Keep what was just written: the next read or write needs no parse, and a
    // rewrite inside one modified-time tick cannot pass for the old file.
    *kept = written
        .filter(|meta| meta.modified().is_ok())
        .map(|meta| KeptState {
            stamp: FileStamp::of(&meta),
            crc,
            map,
        });
    Ok(())
}

/// Locks `{id}.state.lock` beside the state file at `path` for one write,
/// released when the returned file drops. `None` when the lock cannot be
/// taken (a filesystem without `flock`): the write goes ahead under the
/// in-process lock alone, so a plugin's state never stops saving over it.
fn lock_state_file(path: &Path) -> Option<std::fs::File> {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let lock = path.with_extension("lock");
    let taken = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)
        .and_then(|file| file.lock().map(|()| file));
    match taken {
        Ok(file) => Some(file),
        Err(error) if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) => {
            tracing::warn!(
                path = %lock.display(),
                %error,
                "cannot lock a plugin state file; its writes are not serialised with \
                 another server sharing this data directory"
            );
            None
        }
        Err(error) => {
            debug!(path = %lock.display(), %error, "cannot lock a plugin state file");
            None
        }
    }
}

/// The would-be state map after setting `key` to `value`, refused at the
/// same caps as [`set_state_capped`] — WITHOUT writing. `create-collection`
/// pre-flights its ledger append through this, so a cap refusal happens
/// before the collection exists rather than after (which would orphan an
/// unowned, unmanageable collection). Past the key and value caps it takes
/// the map kept for the file out of `kept` (the pre-flight, which holds no
/// slot lock, passes none), so a write refused at the total cap or failing
/// on disk keeps nothing and the next call reads the file.
fn state_after_set(
    path: &std::path::Path,
    kept: &mut Option<KeptState>,
    key: &str,
    value: Option<Vec<u8>>,
    total_cap: usize,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    if key.len() > STATE_KEY_MAX {
        return Err(format!("state key exceeds {STATE_KEY_MAX} bytes"));
    }
    if let Some(v) = &value
        && v.len() > STATE_VALUE_MAX
    {
        return Err(format!("state value exceeds {STATE_VALUE_MAX} bytes"));
    }
    let mut map = read_state_for_write(path, kept.take())?;
    match value {
        Some(v) => {
            map.insert(key.to_owned(), to_hex(&v));
        }
        None => {
            map.remove(key);
        }
    }
    // Logical size: hex stores two chars per byte.
    let total: usize = map.iter().map(|(k, v)| k.len() + v.len() / 2).sum();
    if total > total_cap {
        return Err(format!(
            "plugin state would exceed {total_cap} bytes in total"
        ));
    }
    Ok(map)
}

/// Cap on collection membership operations per call.
pub(crate) const COLLECTION_IDS_MAX: usize = 1000;
/// Cap on a created collection's name — the one guest string in the write
/// family that had no bound (same abuse-guard size as state keys).
const COLLECTION_NAME_MAX: usize = 256;
/// The host-reserved state key listing collection ids a plugin owns.
const OWNED_COLLECTIONS_KEY: &str = "host:collections";

pub(crate) fn parse_uuid(what: &str, raw: &str) -> Result<Uuid, String> {
    raw.parse()
        .map_err(|_| format!("{what} `{raw}` is not a valid UUID"))
}

/// Executes `set-user-data` — the strongest write a plugin has; logged at
/// debug with the plugin named, and counted in the guest call's info line
/// ([`HostState::log_user_data_writes`](crate::bindings::HostState::log_user_data_writes);
/// see the WIT trust note).
///
/// # Errors
/// Invalid ids, a date that is none or is to come, a play count beyond what is
/// stored, or a manager failure, as the guest-visible string.
pub fn set_user_data(
    cx: &Collaborators,
    plugin_name: &str,
    user_id: &str,
    item_id: &str,
    update: &crate::bindings::types::UserDataUpdate,
) -> Result<(), String> {
    use crate::bindings::types::LikeChange;
    let uid = parse_uuid("user-id", user_id)?;
    let iid = parse_uuid("item-id", item_id)?;
    tracing::debug!(
        plugin = plugin_name,
        user_id = %uid,
        item_id = %iid,
        played = ?update.played,
        favorite = ?update.favorite,
        position = ?update.playback_position_ticks,
        last_played = ?update.last_played_date,
        play_count = ?update.play_count,
        likes = ?update.likes,
        "wasm plugin writes user data"
    );
    let watched = |text: &String| match crate::answered_date(text) {
        None => Err("last-played-date is not an ISO-8601 date".to_owned()),
        Some(date) if date > chrono::Utc::now() => {
            Err("last-played-date is in the future".to_owned())
        }
        Some(date) => Ok(date),
    };
    let last_played_date = update.last_played_date.as_ref().map(watched).transpose()?;
    let play_count = update.play_count.map(i32::try_from).transpose();
    let dto = ferrofin_model::dto::UpdateUserItemDataDto {
        played: update.played,
        is_favorite: update.favorite,
        playback_position_ticks: update.playback_position_ticks,
        last_played_date,
        play_count: play_count.map_err(|_| "play-count is too large".to_owned())?,
        likes: match update.likes {
            Some(LikeChange::Like) => Some(true),
            Some(LikeChange::Dislike) => Some(false),
            Some(LikeChange::Clear) | None => None,
        },
        ..Default::default()
    };
    let clear_likes = update.likes == Some(LikeChange::Clear);
    // `Import`, as upstream's sync plugins save.
    let save = cx.user_data.save_user_data_with_reason(
        uid,
        iid,
        &dto,
        clear_likes,
        ferrofin_model::entities::UserDataSaveReason::Import,
    );
    cx.handle
        .block_on(save)
        .map_err(|e| format!("user-data write failed: {e}"))
}

/// Executes `write-lyrics`. `size_cap` bounds the payload
/// (`FERROFIN_WASM_WRITE_CONTENT_MB` — settings-class writes, not media).
///
/// # Errors
/// Cap/format violations or a manager failure.
pub fn write_lyrics(
    cx: &Collaborators,
    size_cap: usize,
    item_id: &str,
    format: &str,
    content: &[u8],
) -> Result<(), String> {
    if content.len() > size_cap {
        return Err(format!("lyrics exceed the {size_cap}-byte cap"));
    }
    let iid = parse_uuid("item-id", item_id)?;
    let text = std::str::from_utf8(content).map_err(|_| "lyrics must be UTF-8".to_owned())?;
    cx.handle
        .block_on(cx.lyrics.save_lyric(iid, format, text.as_bytes()))
        .map(|_| ())
        .map_err(|e| format!("lyric write failed: {e}"))
}

/// Executes `write-subtitles`. `size_cap` bounds the payload
/// (`FERROFIN_WASM_WRITE_CONTENT_MB`). The save records no stream, so the
/// item's refresh is queued after it, as the subtitle upload route does: its
/// probe records the file. A refresh that cannot be queued is logged and the
/// write still succeeds: the file is saved, and the next scan records it.
///
/// # Errors
/// Cap violations or a failed save.
pub fn write_subtitles(
    cx: &Collaborators,
    size_cap: usize,
    item_id: &str,
    language: &str,
    format: &str,
    content: &[u8],
) -> Result<(), String> {
    if content.len() > size_cap {
        return Err(format!("subtitles exceed the {size_cap}-byte cap"));
    }
    let iid = parse_uuid("item-id", item_id)?;
    let response = ferrofin_traits::subtitles::SubtitleResponse {
        language: language.to_owned(),
        format: format.to_owned(),
        is_forced: false,
        is_hearing_impaired: false,
        content: content.to_vec(),
    };
    cx.handle
        .block_on(cx.subtitles.upload_subtitle(iid, &response))
        .map_err(|e| format!("subtitle write failed: {e}"))?;
    // A retry after a saved file would write a second one (`{name}.0.srt`).
    let queued = cx.handle.block_on(async {
        match cx.library.get_item_by_id(iid).await? {
            Some(item) => {
                let options = ferrofin_traits::providers::MetadataRefreshOptions::default();
                cx.library.queue_item_refresh(&item, &options).await
            }
            None => Ok(()),
        }
    });
    if let Err(error) = queued {
        tracing::warn!(item_id = %iid, %error, "subtitle saved, but its item refresh was not queued");
    }
    Ok(())
}

/// The plugin's owned-collection ledger (host-reserved state).
fn owned_collections(state_path: Option<&std::path::Path>) -> Vec<String> {
    state_path
        .and_then(|p| get_state(Some(p), OWNED_COLLECTIONS_KEY))
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Executes `create-collection` (plugin-owned; recorded in the ledger).
///
/// # Errors
/// Cap violations, missing state, an uninstalled plugin, or a manager failure.
pub fn create_collection(
    cx: &Collaborators,
    plugin_id: &str,
    state_path: Option<&std::path::Path>,
    total_cap: usize,
    name: &str,
    item_ids: &[String],
) -> Result<String, String> {
    if item_ids.len() > COLLECTION_IDS_MAX {
        return Err(format!("at most {COLLECTION_IDS_MAX} items per call"));
    }
    if name.len() > COLLECTION_NAME_MAX {
        return Err(format!(
            "collection name exceeds {COLLECTION_NAME_MAX} bytes"
        ));
    }
    let ids: Vec<Uuid> = item_ids
        .iter()
        .map(|s| parse_uuid("item id", s))
        .collect::<Result<_, _>>()?;
    // Pre-flight the ledger append with a same-size placeholder (every
    // canonical UUID renders to 36 chars), so a refusal — no state in this
    // context, an uninstalled plugin, or the state cap — happens BEFORE the
    // collection exists.
    let p = state_path.ok_or("state is not available in this context")?;
    drop(hold_files(cx.plugins.as_ref(), plugin_id)?);
    let mut prospective = owned_collections(state_path);
    prospective.push(Uuid::nil().to_string());
    let bytes = serde_json::to_vec(&prospective).map_err(|e| format!("ledger: {e}"))?;
    state_after_set(p, &mut None, OWNED_COLLECTIONS_KEY, Some(bytes), total_cap)?;
    let options = ferrofin_traits::collections::CollectionCreationOptions {
        name: name.to_owned(),
        parent_id: None,
        is_locked: false,
        item_id_list: ids,
        user_ids: Vec::new(),
    };
    let entity = cx
        .handle
        .block_on(cx.collections.create_collection(&options))
        .map_err(|e| format!("collection create failed: {e}"))?;
    let id = Uuid::parse_str(&entity.id)
        .map(|u| u.to_string())
        .unwrap_or(entity.id);
    let mut owned = owned_collections(state_path);
    owned.push(id.clone());
    let bytes = serde_json::to_vec(&owned).map_err(|e| format!("ledger: {e}"))?;
    // Not held while the collection is made, which waits on the database: an
    // uninstall in between leaves the collection to the library, as one made
    // before the uninstall is.
    let _hold = hold_files(cx.plugins.as_ref(), plugin_id)?;
    set_state_capped(state_path, OWNED_COLLECTIONS_KEY, Some(bytes), total_cap)?;
    Ok(id)
}

/// Executes `update-collection` — refused for collections the plugin does
/// not own (the ledger is host-reserved state a guest cannot edit).
///
/// # Errors
/// Ownership/cap violations or a manager failure.
pub fn update_collection(
    cx: &Collaborators,
    state_path: Option<&std::path::Path>,
    collection_id: &str,
    add: &[String],
    remove: &[String],
) -> Result<(), String> {
    if add.len() > COLLECTION_IDS_MAX || remove.len() > COLLECTION_IDS_MAX {
        return Err(format!("at most {COLLECTION_IDS_MAX} items per call"));
    }
    let cid = parse_uuid("collection-id", collection_id)?;
    // Compare the canonical rendering, not the raw guest string, so a
    // valid-but-unhyphenated UUID is not spuriously refused (the ledger
    // stores canonical ids).
    let canonical = cid.to_string();
    if !owned_collections(state_path)
        .iter()
        .any(|c| c.eq_ignore_ascii_case(&canonical))
    {
        return Err(format!(
            "collection {collection_id} is not owned by this plugin — plugins may only \
modify collections they created"
        ));
    }
    let to_uuid = |v: &[String]| -> Result<Vec<Uuid>, String> {
        v.iter().map(|s| parse_uuid("item id", s)).collect()
    };
    let add = to_uuid(add)?;
    let remove = to_uuid(remove)?;
    if !add.is_empty() {
        cx.handle
            .block_on(cx.collections.add_to_collection(cid, &add))
            .map_err(|e| format!("collection add failed: {e}"))?;
    }
    if !remove.is_empty() {
        cx.handle
            .block_on(cx.collections.remove_from_collection(cid, &remove))
            .map_err(|e| format!("collection remove failed: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{
        EgressPolicy, GuestHttp, PrivateAllowList, http_fetch, index_number_end, summarize,
    };
    use crate::bindings::types::HttpRequest;
    use ferrofin_db::entities::base_items::BaseItemEntity;

    #[test]
    fn summarize_projects_audio_metadata_and_sorted_provider_ids() {
        let item = BaseItemEntity {
            id: "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF01".to_owned(),
            name: Some("Track".to_owned()),
            type_: "Audio".to_owned(),
            artists: Some("Artist A|Artist B".to_owned()),
            album_artists: Some("Album Artist|Second".to_owned()),
            album: Some("Album".to_owned()),
            index_number: Some(4),
            parent_index_number: Some(2),
            tags: Some("rock|favorite".to_owned()),
            genres: Some("Rock||Pop".to_owned()),
            media_type: Some("Audio".to_owned()),
            overview: Some("An overview".to_owned()),
            tagline: Some("A tagline".to_owned()),
            official_rating: Some("PG".to_owned()),
            original_title: Some("Original".to_owned()),
            sort_name: Some("Track, The".to_owned()),
            studios: Some("Studio A|Studio B".to_owned()),
            series_name: Some("Series".to_owned()),
            season_name: Some("Season 1".to_owned()),
            episode_title: Some("Episode".to_owned()),
            ..BaseItemEntity::default()
        };
        let summary = summarize(
            &item,
            None,
            vec![
                ("MusicBrainzTrack".to_owned(), "track-1".to_owned()),
                ("MusicBrainzRecording".to_owned(), "rec-1".to_owned()),
            ],
        );
        assert_eq!(summary.name, "Track");
        assert_eq!(summary.kind, "Audio");
        assert_eq!(summary.artists, vec!["Artist A", "Artist B"]);
        assert_eq!(summary.album_artists, vec!["Album Artist", "Second"]);
        assert_eq!(summary.album.as_deref(), Some("Album"));
        assert_eq!(summary.index_number, Some(4));
        assert_eq!(summary.parent_index_number, Some(2));
        assert_eq!(summary.tags, vec!["rock", "favorite"]);
        assert_eq!(summary.genres, vec!["Rock", "Pop"]);
        assert_eq!(summary.media_type.as_deref(), Some("Audio"));
        assert_eq!(summary.overview.as_deref(), Some("An overview"));
        assert_eq!(summary.tagline.as_deref(), Some("A tagline"));
        assert_eq!(summary.official_rating.as_deref(), Some("PG"));
        assert_eq!(summary.original_title.as_deref(), Some("Original"));
        assert_eq!(summary.sort_name.as_deref(), Some("Track, The"));
        assert_eq!(summary.studios, vec!["Studio A", "Studio B"]);
        assert_eq!(summary.series_name.as_deref(), Some("Series"));
        assert_eq!(summary.season_name.as_deref(), Some("Season 1"));
        assert_eq!(summary.episode_title.as_deref(), Some("Episode"));
        assert_eq!(
            summary.provider_ids,
            vec![
                ("MusicBrainzRecording".to_owned(), "rec-1".to_owned()),
                ("MusicBrainzTrack".to_owned(), "track-1".to_owned()),
            ]
        );
    }

    #[test]
    fn summarize_projects_an_episode_and_its_watch_state() {
        let mut item = BaseItemEntity {
            id: "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF01".to_owned(),
            type_: "MediaBrowser.Controller.Entities.TV.Episode".to_owned(),
            index_number: Some(4),
            data: Some(r#"{"IndexNumberEnd":5}"#.to_owned()),
            series_id: Some("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF02".to_owned()),
            season_id: Some("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF03".to_owned()),
            critic_rating: Some(87.0),
            is_virtual_item: true,
            ..BaseItemEntity::default()
        };
        let watched = ferrofin_model::dto::UserItemDataDto {
            play_count: 3,
            last_played_date: Some("2026-12-24T20:15:00Z".parse().unwrap()),
            likes: Some(false),
            played: true,
            is_favorite: false,
            playback_position_ticks: 0,
            rating: None,
            played_percentage: None,
            unplayed_item_count: None,
            key: String::new(),
            item_id: uuid::Uuid::nil(),
        };
        let summary = summarize(&item, Some(&watched), Vec::new());
        assert_eq!(summary.kind, "Episode");
        assert_eq!(
            (summary.index_number, summary.index_number_end),
            (Some(4), Some(5))
        );
        assert_eq!(
            summary.series_id.as_deref(),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff02")
        );
        assert_eq!(
            summary.season_id.as_deref(),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff03")
        );
        assert_eq!(summary.critic_rating, Some(87.0));
        assert!(summary.is_missing);
        assert_eq!(summary.play_count, Some(3));
        assert_eq!(
            summary.last_played_date.as_deref(),
            Some("2026-12-24T20:15:00+00:00")
        );
        assert_eq!(summary.likes, Some(false));

        // Without a user nothing says what anyone watched.
        let summary = summarize(&item, None, Vec::new());
        assert_eq!(
            (summary.play_count, summary.last_played_date, summary.likes),
            (None, None, None)
        );
        for data in [
            None,
            Some("{}"),
            Some("not JSON"),
            Some(r#"{"IndexNumberEnd":null}"#),
        ] {
            item.data = data.map(str::to_owned);
            assert_eq!(index_number_end(&item), None, "{data:?}");
        }
    }

    /// A listener on `127.0.0.1`, and a socket that holds the same port on
    /// `::1` (gl-1522; `ferrofin-providers`' `mock_http::loopback_listener`).
    /// Keep the socket as long as the listener.
    ///
    /// A client given `localhost` tries `::1` first. The held port is bound and
    /// never listening, so it refuses that connection at once, and the client
    /// goes on to `127.0.0.1`. A free port there could be another test
    /// process's listener, or a host service that listens on IPv6 only, and
    /// that one would get the request instead.
    ///
    /// The hold is exclusive only while its socket does not set
    /// `SO_REUSEADDR`, which a `TcpSocket` does not. The socket is `None` on a
    /// host with no IPv6 loopback, where no listener can take the port either.
    fn loopback_listener() -> (std::net::TcpListener, Option<tokio::net::TcpSocket>) {
        loop {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let Ok(held) = tokio::net::TcpSocket::new_v6() else {
                return (listener, None);
            };
            match held.bind((std::net::Ipv6Addr::LOCALHOST, port).into()) {
                Ok(()) => return (listener, Some(held)),
                // Already taken on `::1`: take another port.
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(_) => return (listener, None),
            }
        }
    }

    /// A loopback HTTP/1.1 server that keeps connections open and answers
    /// every request `200 ok`. Returns its port, how many connections it has
    /// accepted, and its port's hold on `::1` ([`loopback_listener`]), which
    /// the caller keeps while it fetches.
    fn keep_alive_server() -> (u16, Arc<AtomicUsize>, Option<tokio::net::TcpSocket>) {
        let (listener, ipv6) = loopback_listener();
        let port = listener.local_addr().expect("addr").port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut pending = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    loop {
                        let Ok(read) = stream.read(&mut chunk) else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        pending.extend_from_slice(&chunk[..read]);
                        while let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                            pending.drain(..end + 4);
                            if stream
                                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (port, accepted, ipv6)
    }

    /// An admin's list that names `localhost`.
    fn localhost() -> PrivateAllowList {
        PrivateAllowList::parse("localhost").0
    }

    fn get(url: String) -> HttpRequest {
        HttpRequest {
            method: "GET".to_owned(),
            url,
            headers: Vec::new(),
            body: None,
        }
    }

    /// The point of the shared vetted client: hostname fetches under the
    /// private-address policy reuse a pooled connection instead of building a
    /// client (and a connection) per call. `localhost` is listed so the vetted
    /// client may reach the loopback server; everything else is the production
    /// path.
    #[test]
    fn vetted_fetches_to_one_host_share_a_connection() {
        let (port, accepted, _ipv6) = keep_alive_server();
        let http =
            GuestHttp::with_proxies(Duration::from_secs(5), localhost(), None).expect("clients");
        let egress = EgressPolicy::parse(&["localhost".to_owned()]);
        for path in ["first", "second"] {
            let response = http_fetch(
                &http,
                "test-plugin",
                1024,
                false,
                &egress,
                Duration::from_secs(5),
                &get(format!("http://localhost:{port}/{path}")),
            )
            .expect("fetch");
            assert_eq!(response.body, b"ok");
        }
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "the second fetch reuses the first one's connection"
        );
    }

    /// With a proxy configured, hostname fetches under the policy go through
    /// one client too, so the second reuses the first's connection instead of
    /// building a client per call; each is still vetted first. (No proxy is set
    /// in the test's environment, so the client reaches the host directly, as
    /// one the proxy settings do not cover, and its resolver vets it.)
    #[test]
    fn proxied_fetches_to_one_host_share_a_connection() {
        let (port, accepted, _ipv6) = keep_alive_server();
        let http = GuestHttp::with_proxies(Duration::from_secs(5), localhost(), Some(Vec::new()))
            .expect("clients");
        let egress = EgressPolicy::parse(&["localhost".to_owned()]);
        for path in ["first", "second"] {
            let response = http_fetch(
                &http,
                "test-plugin",
                1024,
                false,
                &egress,
                Duration::from_secs(5),
                &get(format!("http://localhost:{port}/{path}")),
            )
            .expect("fetch");
            assert_eq!(response.body, b"ok");
        }
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "the second fetch reuses the first one's connection"
        );
    }

    /// gl-1795: the proxied client vets every name it resolves itself (a host
    /// it reaches directly) at connect, so nothing is kept per host the guest
    /// names: a loopback name is refused, and nothing is sent. (No proxy is
    /// set in the test's environment, so the client reaches `localhost`
    /// directly.)
    #[test]
    fn the_proxied_client_vets_a_name_it_connects_to() {
        let (port, accepted, _ipv6) = keep_alive_server();
        let http = GuestHttp::with_proxies(
            Duration::from_secs(5),
            PrivateAllowList::default(),
            Some(Vec::new()),
        )
        .expect("clients");
        let proxied = http.proxied.as_ref().expect("a proxied client");
        let error = proxied
            .get(format!("http://localhost:{port}/x"))
            .send()
            .expect_err("a loopback name is refused");
        let text = super::request_failure(error, "test-plugin").into_text();
        assert!(
            text.starts_with("destination `localhost` resolves to the private/loopback address"),
            "{text}"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
    }

    /// A proxy whose own name does not resolve, or is refused because the
    /// proxied resolver was not told it is the proxy's, fails the request with
    /// the transport error: the proxy's name, which the guest never chose, is
    /// not told to it.
    #[test]
    fn a_proxy_that_fails_is_not_named_to_the_guest() {
        for (proxy, exempt) in [
            (
                "http://proxy.invalid:3128",
                vec!["proxy.invalid".to_owned()],
            ),
            ("http://localhost:9", Vec::new()),
        ] {
            let client = reqwest::blocking::Client::builder()
                .proxy(reqwest::Proxy::all(proxy).expect("proxy"))
                .dns_resolver(Arc::new(super::PublicOnlyResolver::except_proxies(
                    Arc::new(PrivateAllowList::default()),
                    exempt,
                )))
                .build()
                .expect("client");
            let error = client
                .get("http://example.test/")
                .send()
                .expect_err("the proxy fails");
            let text = super::request_failure(error, "test-plugin").into_text();
            assert!(
                text.starts_with("request failed:")
                    && !text.contains("proxy.invalid")
                    && !text.contains("localhost"),
                "{proxy}: {text}"
            );
        }
    }

    /// With a proxy configured, the proxy would resolve a hostname out of the
    /// resolver's sight, so it is vetted before anything is sent.
    #[test]
    fn a_proxied_hostname_is_vetted_before_sending() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let http = GuestHttp::with_proxies(
            Duration::from_secs(5),
            PrivateAllowList::default(),
            Some(Vec::new()),
        )
        .expect("clients");
        let err = http_fetch(
            &http,
            "untrusted-plugin",
            1024,
            false,
            &EgressPolicy::parse(&["localhost".to_owned()]),
            Duration::from_secs(5),
            &get(format!("http://localhost:{port}/x")),
        )
        .expect_err("refused");
        assert!(
            err.contains("destination `localhost` resolves to the private/loopback address")
                && err.contains("FERROFIN_WASM_PRIVATE_HTTP_ALLOW"),
            "got: {err}"
        );
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "nothing was sent"
        );
    }

    /// Puts `key` into the map kept for `path` and nowhere else, so a write
    /// that builds on the kept map shows it and one that parses the file
    /// does not.
    fn mark_kept_map(path: &std::path::Path, key: &str) {
        super::state_slot(path)
            .lock()
            .expect("slot")
            .as_mut()
            .expect("a kept map")
            .map
            .insert(key.to_owned(), "6b".to_owned());
    }

    fn read(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).expect("read")
    }

    /// A `set-state` builds on the map kept for the file while the file
    /// holds the bytes that map came from, instead of reading and parsing
    /// the whole file again: for a map a write just made, and for one a
    /// `get-state` read from the file.
    #[test]
    fn set_state_builds_on_the_kept_map_while_the_file_is_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("plugin.state.json");
        super::set_state(Some(&path), "a", Some(b"1".to_vec())).expect("set a");
        mark_kept_map(&path, "kept");
        super::set_state(Some(&path), "b", Some(b"2".to_vec())).expect("set b");
        assert_eq!(read(&path), r#"{"a":"31","b":"32","kept":"6b"}"#);

        std::fs::write(&path, br#"{"c":"33"}"#).expect("rewrite");
        assert_eq!(super::get_state(Some(&path), "c"), Some(b"3".to_vec()));
        mark_kept_map(&path, "kept");
        super::set_state(Some(&path), "d", Some(b"4".to_vec())).expect("set d");
        assert_eq!(read(&path), r#"{"c":"33","d":"34","kept":"6b"}"#);
    }

    /// A write refused at the key or value cap reads nothing and leaves the
    /// kept map in place; one refused at the total cap keeps nothing, so the
    /// next write reads the file; and with the file removed, a write starts
    /// from an empty map, not from the kept one.
    #[test]
    fn set_state_keeps_the_kept_map_only_while_it_matches_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("plugin.state.json");
        super::set_state(Some(&path), "a", Some(b"1".to_vec())).expect("set a");
        mark_kept_map(&path, "m1");
        let long_key = "k".repeat(super::STATE_KEY_MAX + 1);
        super::set_state(Some(&path), &long_key, None).expect_err("key cap");
        let big = vec![0; super::STATE_VALUE_MAX + 1];
        super::set_state(Some(&path), "v", Some(big)).expect_err("value cap");
        super::set_state(Some(&path), "b", Some(b"2".to_vec())).expect("set b");
        assert_eq!(read(&path), r#"{"a":"31","b":"32","m1":"6b"}"#);

        mark_kept_map(&path, "m2");
        super::set_state_capped(Some(&path), "c", Some(vec![0; 64]), 16).expect_err("total cap");
        super::set_state(Some(&path), "d", Some(b"4".to_vec())).expect("set d");
        assert_eq!(read(&path), r#"{"a":"31","b":"32","d":"34","m1":"6b"}"#);

        mark_kept_map(&path, "m3");
        std::fs::remove_file(&path).expect("remove");
        super::set_state(Some(&path), "e", Some(b"5".to_vec())).expect("set e");
        assert_eq!(read(&path), r#"{"e":"35"}"#);
    }

    /// gl-1155: two servers on one data directory (a rolling update) write
    /// one plugin's state under two per-process locks. The second spelling
    /// of the path, through a symlinked directory, gets a lock of its own as
    /// the other server's process would, while naming the same files. Every
    /// write lands, none tears the file, and no temporary file is left.
    #[cfg(unix)]
    #[test]
    fn set_state_holds_between_two_servers_writing_one_file() {
        const WRITES: usize = 100;
        let dir = tempfile::tempdir().expect("tempdir");
        std::os::unix::fs::symlink(dir.path(), dir.path().join("other")).expect("symlink");
        let paths = [
            dir.path().join("plugin.state.json"),
            dir.path().join("other").join("plugin.state.json"),
        ];
        std::thread::scope(|scope| {
            for (server, path) in paths.iter().enumerate() {
                scope.spawn(move || {
                    for write in 0..WRITES {
                        super::set_state(Some(path), &format!("{server}-{write}"), Some(vec![1]))
                            .expect("set");
                    }
                });
            }
        });
        let map: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&read(&paths[0])).expect("a whole file");
        assert_eq!(map.len(), 2 * WRITES, "every write kept");
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["other", "plugin.state.json", "plugin.state.lock"]);
    }

    /// gl-1155: a lock file that cannot be taken (here a directory, which no
    /// open for writing gets) leaves each write to its process's own lock, as
    /// an older server without the lock file writes. Two such writers may
    /// drop each other's updates, but every write succeeds, the file stays
    /// whole, and no temporary file is left: each write has a temporary file
    /// of its own.
    #[cfg(unix)]
    #[test]
    fn set_state_stays_whole_without_the_lock_file() {
        const WRITES: usize = 100;
        let dir = tempfile::tempdir().expect("tempdir");
        std::os::unix::fs::symlink(dir.path(), dir.path().join("other")).expect("symlink");
        std::fs::create_dir(dir.path().join("plugin.state.lock")).expect("unlockable");
        let paths = [
            dir.path().join("plugin.state.json"),
            dir.path().join("other").join("plugin.state.json"),
        ];
        std::thread::scope(|scope| {
            for (server, path) in paths.iter().enumerate() {
                scope.spawn(move || {
                    for write in 0..WRITES {
                        super::set_state(Some(path), &format!("{server}-{write}"), Some(vec![1]))
                            .expect("set");
                    }
                });
            }
        });
        let map: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&read(&paths[0])).expect("a whole file");
        assert!(!map.is_empty());
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["other", "plugin.state.json", "plugin.state.lock"]);
    }
}
