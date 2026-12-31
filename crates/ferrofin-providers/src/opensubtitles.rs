//! OpenSubtitles subtitle provider — a [`SubtitleProvider`] over the
//! opensubtitles.com REST API v1.
//!
//! Faithful to Jellyfin's OpenSubtitles **plugin**: the provider is a
//! compiled-in Ferrofin plugin ([`PLUGIN_ID`] / [`PLUGIN_NAME`]) whose credentials
//! ([`OpenSubtitlesConfig`] — account + optional API key override) are set through
//! the plugin's own settings page ([`config_pages`]), which saves them with
//! `POST /Plugins/{id}/Configuration`, and read back via the [`PluginManager`].
//! Jellyfin's shared application key is used by default. Downloads and
//! automated searches still require an
//! OpenSubtitles account; with no account or explicit key configured, the
//! provider remains inactive.
//!
//! Searches and downloads share one login, as the plugin's
//! `OpenSubtitlesAuthenticator` does: an account logs in before its first
//! search or download, and the token is reused until 5 minutes before it
//! expires (23 hours when its expiry cannot be read), or until the plugin's
//! settings are saved. A failed login is not retried for a minute, doubling
//! up to an hour, and an account the API refuses is saved as
//! `CredentialsInvalid` until its settings are saved again. The account's
//! daily quota is tracked, so a spent quota stops downloads until its reset
//! time, and automated searches until the login is renewed, instead of
//! logging in again for every file.
//!
//! Every request, the download link's included, goes through the plugin's
//! own rate limiter rather than the shared one (`client_side_rate_limiter`,
//! owner decision D2): 5 a second, a 429's backoff waited out up to 10
//! seconds, and a request tried at most 3 times on a 429 or a 502. Once
//! OpenSubtitles answers `426 Upgrade Required`, nothing more is sent until
//! the server restarts: searches find nothing, and downloads and the login
//! check fail with a message to update Ferrofin. A search answered 429 finds
//! nothing either, and says so at most once a minute.
//!
//! API shape (<https://opensubtitles.stoplight.io>): every call carries the
//! `Api-Key` header and a descriptive `User-Agent`; `POST /login` exchanges the
//! account for a bearer token, `GET /subtitles` searches, and `POST /download`
//! turns a `file_id` into a one-time download link whose body is the subtitle.
//!
//! That link is a destination OpenSubtitles chose, so it is fetched through
//! the guard image downloads use (`GuardedHttp`): a private address is
//! refused on the link and on every redirect from it, unless the server's
//! `subtitle_private_http_allow` lists it
//! ([`with_link_destinations`](OpenSubtitlesProvider::with_link_destinations)).
//! The plugin downloads it with a default `HttpClient`; the guard is a
//! divergence (owner decision 2026-11-03, gl-1160).

use crate::rate_limit::CountedBody as _;
use crate::rate_limit::{BodyError, RequestError};
use client_side_rate_limiter::{HandledRequest as _, RateLimitedHandler};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use crate::destination::PrivateAllowList;
use crate::error::ProvidersError;
use crate::guarded_http::{FetchKind, GuardedHttp, SendError};
use async_trait::async_trait;
use ferrofin_model::providers::RemoteSubtitleInfo;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::subtitles::{
    ProviderLogin, RateLimitExceeded, SubtitleMediaType, SubtitleProvider, SubtitleResponse,
    SubtitleSearchRequest,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod api_backoff;
mod client_side_rate_limiter;

/// The id of the compiled-in OpenSubtitles plugin (dashboard config key): the
/// plugin's own `OpenSubtitlesPlugin.Id`, which its settings page addresses.
pub const PLUGIN_ID: Uuid = Uuid::from_u128(0x4b9e_d42f_5185_48b5_9803_6ff2_9890_14c4);

/// The id Ferrofin gave the plugin before it took upstream's
/// ([`PLUGIN_ID`]): settings stored under it move to the new id at boot.
pub const LEGACY_PLUGIN_ID: Uuid = Uuid::from_u128(0x4a3f_8e21_6c94_4d17_a2b8_0f5e_9c3d_7a10);

/// The plugin version `/Plugins` reports: the assembly version of the
/// release the port is pinned to (v25, `Directory.Build.props`).
pub const PLUGIN_VERSION: &str = "25.0.0.0";

/// The OpenSubtitles plugin's settings file in Jellyfin's `plugins/configurations`, named after
/// its assembly (`BasePlugin<T>.ConfigurationFileName`), which `/Plugins`
/// reports and adoption imports.
pub const CONFIGURATION_FILE_NAME: &str = "Jellyfin.Plugin.OpenSubtitles.xml";

/// The provider's name, the plugin's `OpenSubtitleDownloader.Name`: the
/// fetcher name a library's `DisabledSubtitleFetchers` and
/// `SubtitleFetcherOrder` hold, each candidate's `ProviderName`, and (as its
/// MD5) the id namespace prefix in [`RemoteSubtitleInfo`].
pub const PLUGIN_NAME: &str = "Open Subtitles";

/// The plugin's dashboard pages, `OpenSubtitlesPlugin.GetPages`: the
/// settings page `opensubtitles` (`Web/opensubtitles.html`) and the script it
/// loads as `__plugin/opensubtitlesjs` (`Web/opensubtitles.js`), byte for byte
/// from jellyfin-plugin-opensubtitles at the plugin's pin in
/// `docs/PLUGINS_UPSTREAM.md` (`3e1ea64`; GPL-3.0). The script is served with
/// the type its resource's name gives, as upstream's
/// `MimeTypes.GetMimeType(EmbeddedResourcePath)` does.
#[must_use]
pub fn config_pages() -> [ferrofin_traits::plugins::PluginConfigPage; 2] {
    let page =
        |name: &str, bytes: &[u8], content_type| ferrofin_traits::plugins::PluginConfigPage {
            name: name.to_owned(),
            bytes: bytes.to_vec(),
            enable_in_main_menu: false,
            content_type,
            display_name: None,
            menu_icon: None,
        };
    [
        page(
            "opensubtitles",
            include_bytes!("../assets/plugins/opensubtitles.html"),
            None,
        ),
        page(
            "opensubtitlesjs",
            include_bytes!("../assets/plugins/opensubtitles.js"),
            Some(ferrofin_model::net::mime_types::get_mime_type(
                "opensubtitles.js",
            )),
        ),
    ]
}

/// The API base URL.
const API_BASE: &str = "https://api.opensubtitles.com/api/v1";

/// Jellyfin's shared application key (`OpenSubtitlesPlugin.ApiKey`).
const DEFAULT_API_KEY: &str = "gUCLWGoAg2PmyseoTM0INFFVPcDCeDlT";

/// The `User-Agent` OpenSubtitles requires (they reject generic agents).
const USER_AGENT: &str = ferrofin_health::USER_AGENT;

/// The `Accept` of every API request: the plugin's `HttpClient` sends `*/*`
/// (`PluginServiceRegistrator`).
const ACCEPT_ANY: &str = "*/*";

/// How often an automated search says the daily quota is spent, and a
/// search that it is rate limited: the plugin's `_lastRatelimitLog` and
/// `_lastSearchRatelimitLog` interval.
const LIMIT_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// How long before its expiry a token is renewed (`_renewalMargin`).
const RENEWAL_MARGIN: chrono::TimeDelta = chrono::TimeDelta::minutes(5);

/// How long a token is used when its expiry cannot be trusted
/// (`_fallbackLifetime`).
const FALLBACK_LIFETIME: chrono::TimeDelta = chrono::TimeDelta::hours(23);

/// The wait after a first failed login (`_minLoginBackoff`).
const MIN_LOGIN_BACKOFF: chrono::TimeDelta = chrono::TimeDelta::minutes(1);

/// The longest wait between failed logins (`_maxLoginBackoff`).
const MAX_LOGIN_BACKOFF: chrono::TimeDelta = chrono::TimeDelta::hours(1);

/// What a download refused twice fails with (`SendAuthenticatedAsync`).
const REJECTED_LOGIN: &str =
    "OpenSubtitles rejected the login, please check the credentials in the plugin settings";

/// What a download without a login fails with (`SendAuthenticatedAsync`).
const NO_LOGIN: &str = "Unable to login to OpenSubtitles";

/// What the login check and a download fail with once OpenSubtitles
/// answered `426 Upgrade Required` (`09fc500`), naming Ferrofin, which
/// carries the provider, where the plugin names itself.
const UPGRADE_REQUIRED: &str =
    "This version of Ferrofin is no longer supported by OpenSubtitles, please update Ferrofin";

/// The download link's fetch, for its log lines; it is sent through [`RateLimitedHandler`].
static LINK_FETCH: FetchKind = FetchKind::new(
    "opensubtitles",
    "subtitle",
    "subtitle downloads",
    "subtitle_private_http_allow (FERROFIN_SUBTITLE_PRIVATE_HTTP_ALLOW) lists it",
    Some(USER_AGENT),
);

/// The dashboard-managed OpenSubtitles credentials (the plugin configuration).
///
/// Serialized as the plugin's opaque config bytes; PascalCase mirrors the C#
/// plugin's `PluginConfiguration` field names so a dashboard config page maps 1:1.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct OpenSubtitlesConfig {
    /// Optional API key override. Empty or whitespace uses Jellyfin's shared key.
    pub api_key: SecretString,
    /// The account username.
    pub username: String,
    /// The account password.
    pub password: SecretString,
    /// Whether the API refused the account (the plugin's
    /// `CredentialsInvalid`): no login is tried with it until the settings are
    /// saved again.
    pub credentials_invalid: bool,
}

impl OpenSubtitlesConfig {
    /// Whether an account or explicit API key is configured. An account uses
    /// the shared application key; an explicit key alone still permits manual
    /// searches.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        !self.api_key.expose_secret().trim().is_empty()
            || (!self.username.trim().is_empty()
                && !self.password.expose_secret().trim().is_empty())
    }

    /// Whether an account is configured: both a username and a password
    /// (`Login`'s `IsNullOrWhiteSpace` checks). Downloads and automated
    /// searches need one.
    #[must_use]
    pub fn has_account(&self) -> bool {
        !self.username.trim().is_empty() && !self.password.expose_secret().trim().is_empty()
    }

    /// Whether `other` names the same account and key.
    fn same_account(&self, other: &Self) -> bool {
        self.username == other.username
            && self.password.expose_secret() == other.password.expose_secret()
            && self.effective_api_key() == other.effective_api_key()
    }

    /// The operator's override, or Jellyfin's shared application key.
    fn effective_api_key(&self) -> &str {
        let key = self.api_key.expose_secret().trim();
        if key.is_empty() { DEFAULT_API_KEY } else { key }
    }
}

// ── wire DTOs ───────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct LoginRequest<'a> {
    username: &'a str,
    password: &'a str,
}

#[derive(Deserialize)]
struct LoginResponse {
    /// Blank when absent, which counts as a failed login.
    #[serde(default)]
    token: String,
    /// The account the token belongs to (upstream's `LoginInfo.User`).
    #[serde(default)]
    user: Option<LoginUser>,
}

/// The account block of a login reply (upstream's `UserInfo`).
#[derive(Deserialize)]
struct LoginUser {
    /// The account's allowed downloads per day.
    #[serde(default)]
    allowed_downloads: Option<i32>,
}

/// An error reply's `{"message": …}` (upstream's `ErrorResponse`).
#[derive(Deserialize)]
struct ErrorReply {
    message: Option<String>,
}

/// Why a login produced no token.
enum LoginFailure {
    /// OpenSubtitles answered with a failure status and this body.
    Rejected {
        status: reqwest::StatusCode,
        body: String,
    },
    /// The request itself failed.
    Request(ServiceError),
}

/// One page of `GET /subtitles` (`SearchResult`).
#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    total_pages: i32,
    #[serde(default)]
    page: i32,
    #[serde(default)]
    data: Vec<SearchItem>,
}

#[derive(Deserialize)]
struct SearchItem {
    #[serde(default)]
    attributes: SearchAttributes,
}

/// One result's `Attributes`. The plugin's non-nullable numbers
/// (`DownloadCount`, `Ratings`, `Fps`) read an absent one as zero; an absent
/// `upload_date` leaves the candidate's `DateCreated` out, where the plugin's
/// non-nullable `DateTime` would send 0001-01-01.
#[derive(Deserialize, Default)]
struct SearchAttributes {
    #[serde(default)]
    hearing_impaired: Option<bool>,
    #[serde(default)]
    moviehash_match: Option<bool>,
    #[serde(default)]
    foreign_parts_only: Option<bool>,
    #[serde(default)]
    machine_translated: Option<bool>,
    #[serde(default)]
    ai_translated: Option<bool>,
    #[serde(default)]
    from_trusted: Option<bool>,
    #[serde(default)]
    release: Option<String>,
    #[serde(default)]
    comments: Option<String>,
    #[serde(default)]
    download_count: Option<i32>,
    #[serde(default)]
    ratings: Option<f32>,
    #[serde(default)]
    fps: Option<f32>,
    #[serde(default, deserialize_with = "lenient_time")]
    upload_date: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    uploader: Option<Uploader>,
    #[serde(default)]
    feature_details: Option<FeatureDetails>,
    #[serde(default)]
    files: Vec<SubFile>,
}

/// What a result is for (`FeatureDetails`).
#[derive(Deserialize, Default)]
struct FeatureDetails {
    #[serde(default)]
    feature_type: Option<String>,
    #[serde(default)]
    imdb_id: Option<i64>,
    #[serde(default)]
    season_number: Option<i32>,
    #[serde(default)]
    episode_number: Option<i32>,
}

#[derive(Deserialize, Default)]
struct Uploader {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize, Default)]
struct SubFile {
    #[serde(default)]
    file_id: Option<i64>,
}

/// `GET /infos/languages` (`EncapsulatedLanguageList`).
#[derive(Deserialize)]
struct LanguageList {
    #[serde(default)]
    data: Option<Vec<LanguageCode>>,
}

/// One language the API searches (`LanguageInfo`).
#[derive(Deserialize)]
struct LanguageCode {
    #[serde(default)]
    language_code: Option<String>,
}

#[derive(Serialize)]
struct DownloadRequest {
    file_id: i64,
    sub_format: String,
}

/// `GET /infos/user`: the account's download quota (`EncapsulatedUserInfo`).
/// Read leniently, like every quota field: the quota only informs downloads,
/// so a reply missing part of it must not fail one.
#[derive(Deserialize)]
struct UserInfoResponse {
    #[serde(default)]
    data: Option<UserQuota>,
}

/// The plugin's `UserInfo`: how many downloads are left, and when the quota
/// resets.
#[derive(Deserialize, Default)]
struct UserQuota {
    #[serde(default)]
    remaining_downloads: Option<i32>,
    #[serde(default, rename = "reset_time_utc", deserialize_with = "lenient_time")]
    reset_time: Option<chrono::DateTime<chrono::Utc>>,
}

/// `POST /download` (`SubtitleDownloadInfo`), read leniently: an error reply
/// may carry only part of it.
#[derive(Deserialize, Default)]
struct DownloadResponse {
    #[serde(default)]
    link: Option<String>,
    #[serde(default)]
    remaining: Option<i32>,
    #[serde(default, rename = "reset_time_utc", deserialize_with = "lenient_time")]
    reset_time: Option<chrono::DateTime<chrono::Utc>>,
}

/// An RFC 3339 time, or `None` for anything else (absent, null, malformed).
fn lenient_time<'de, D>(deserializer: D) -> Result<Option<chrono::DateTime<chrono::Utc>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&chrono::Utc)))
}

/// A logged-in OpenSubtitles session: the authenticator's `_login`.
struct Session {
    /// The account and key the token was issued for. A configuration naming
    /// another one needs a new login, as `ConfigurationChanged` forces.
    username: String,
    password: SecretString,
    api_key: SecretString,
    token: SecretString,
    /// When the token is renewed (`_renewAt`, [`renew_at`]).
    renew_at: chrono::DateTime<chrono::Utc>,
    /// The account's quota and its reset time (`LoginInfo.User`), once read.
    quota: Option<UserQuota>,
}

impl Session {
    /// Whether this session belongs to `cfg`'s account and key.
    fn belongs_to(&self, cfg: &OpenSubtitlesConfig) -> bool {
        self.username == cfg.username
            && self.password.expose_secret() == cfg.password.expose_secret()
            && self.api_key.expose_secret() == cfg.effective_api_key()
    }

    /// Whether the token is still used (`TryGetValidLogin`:
    /// `DateTime.UtcNow < _renewAt`).
    fn is_live(&self) -> bool {
        chrono::Utc::now() < self.renew_at
    }

    /// Whether this session holds `token`.
    fn holds(&self, token: &SecretString) -> bool {
        self.token.expose_secret() == token.expose_secret()
    }

    /// Whether the quota is known to be spent (`RemainingDownloads <= 0`).
    fn quota_spent(&self) -> bool {
        self.quota
            .as_ref()
            .and_then(|quota| quota.remaining_downloads)
            .is_some_and(|remaining| remaining <= 0)
    }
}

/// What searches and downloads share: the session, the login backoff
/// (the authenticator's `_login`, `_failures` and `_nextAttempt`), when an
/// automated search last said the quota is spent (the downloader's
/// `_lastRatelimitLog`), and how many settings saves it has applied.
#[derive(Default)]
struct DownloadState {
    session: Option<Session>,
    limit_logged: Option<std::time::Instant>,
    /// Failed logins in a row.
    failures: u32,
    /// No login is tried before this.
    next_attempt: Option<chrono::DateTime<chrono::Utc>>,
    /// The provider's `config_saves` when the state was last reset.
    config_saves: u64,
}

impl DownloadState {
    /// The quota of `cfg`'s account, if its session has read one. The quota
    /// is the account's, so a download's reply updates it whichever of the
    /// account's logins the download used.
    fn account_quota(&mut self, cfg: &OpenSubtitlesConfig) -> Option<&mut UserQuota> {
        self.session
            .as_mut()
            .filter(|session| session.belongs_to(cfg))
            .and_then(|session| session.quota.as_mut())
    }

    /// Drops the session when it still holds `rejected`, the token the API
    /// refused. A concurrent download may already have logged in again, and
    /// its fresh session is kept.
    fn forget_rejected(&mut self, rejected: &SecretString) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.holds(rejected))
        {
            self.session = None;
        }
    }
}

/// The expiry a JWT carries in its payload's `exp` (`LoginInfo.ExpirationDate`).
/// A token with no readable `exp` counts as already expired: the epoch, as
/// upstream's `?.Exp ?? 0`, where upstream gives a token that is no JWT
/// `DateTime.MinValue`; [`renew_at`] treats both alike.
fn token_expiry(token: &str) -> chrono::DateTime<chrono::Utc> {
    #[derive(Deserialize)]
    struct Payload {
        #[serde(default)]
        exp: i64,
    }
    token
        .split('.')
        .nth(1)
        .and_then(decode_base64url)
        .and_then(|payload| serde_json::from_slice::<Payload>(&payload).ok())
        .and_then(|payload| chrono::DateTime::from_timestamp(payload.exp, 0))
        .unwrap_or(chrono::DateTime::UNIX_EPOCH)
}

/// When a token expiring at `expiry` and issued `now` is renewed
/// (`GetLoginAsync`'s `_renewAt`): 5 minutes before it expires, or 23 hours
/// on when that is not more than 5 minutes away (an unreadable expiry, a past
/// one, or a clock skew).
fn renew_at(
    expiry: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    match expiry.checked_sub_signed(RENEWAL_MARGIN) {
        Some(renew) if renew > now + RENEWAL_MARGIN => renew,
        _ => now + FALLBACK_LIFETIME,
    }
}

/// `OnLoginFailed`'s wait before the next login after `failures` failed in a
/// row: a minute, doubled for each failure after the first
/// (`1 min << min(failures - 1, 10)`), at most an hour.
fn login_backoff(failures: u32) -> chrono::TimeDelta {
    let doublings = failures.saturating_sub(1).min(10);
    (MIN_LOGIN_BACKOFF * (1 << doublings)).min(MAX_LOGIN_BACKOFF)
}

/// Decodes unpadded or padded base64url (a JWT segment).
fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    let value = |byte: u8| -> Option<u32> {
        Some(u32::from(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        }))
    };
    let digits = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(digits.len() * 3 / 4);
    for chunk in digits.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut buffer = 0u32;
        for (index, &digit) in chunk.iter().enumerate() {
            buffer |= value(digit)? << (18 - 6 * index);
        }
        let bytes = buffer.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
}

/// The provider-local id of one downloadable file, in the exact shape of the
/// Jellyfin plugin's `BuildSubtitleId`: `srt-{language}-{file_id}[-sdh][-forced]`.
///
/// The language and the flags ride along in the id because the download call
/// only receives the id back — that is how the downloaded stream knows its
/// language (and so its sidecar name) without a second search.
fn build_subtitle_id(language: &str, attrs: &SearchAttributes, file_id: i64) -> String {
    let mut id = format!("srt-{language}-{file_id}");
    if attrs.hearing_impaired.unwrap_or(false) {
        id.push_str("-sdh");
    }
    if attrs.foreign_parts_only.unwrap_or(false) {
        id.push_str("-forced");
    }
    id
}

/// A parsed provider-local id (the inverse of [`build_subtitle_id`]).
struct ParsedId {
    format: String,
    language: String,
    file_id: i64,
    is_hearing_impaired: bool,
    is_forced: bool,
}

/// Parses `srt-{language}-{file_id}[-sdh][-forced]` like the plugin's
/// `GetSubtitlesInternal`: fewer than three `-` parts is its `FormatException`,
/// and the file id is `int.Parse`'s (surrounding white space allowed, an
/// `Int32`), failing with .NET's message. Each is a 500 upstream.
fn parse_subtitle_id(id: &str) -> Result<ParsedId, ServiceError> {
    let parts: Vec<&str> = id.split('-').collect();
    if parts.len() < 3 {
        return Err(ServiceError::backend(format!(
            "Invalid subtitle id format: {id}"
        )));
    }
    let digits = parts[2].trim_matches(|c| matches!(c, '\t'..='\r' | ' '));
    let file_id = digits.parse::<i32>().map_err(|error| {
        // .NET checks the format before the range; Rust stops at the overflow.
        let well_formed = digits
            .strip_prefix('+')
            .unwrap_or(digits)
            .bytes()
            .all(|byte| byte.is_ascii_digit());
        ServiceError::backend(match error.kind() {
            std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow
                if well_formed =>
            {
                "Value was either too large or too small for an Int32.".to_owned()
            }
            _ => format!(
                "The input string '{}' was not in a correct format.",
                parts[2]
            ),
        })
    })?;
    let lower = id.to_ascii_lowercase();
    Ok(ParsedId {
        format: parts[0].to_owned(),
        language: parts[1].to_owned(),
        file_id: file_id.into(),
        is_hearing_impaired: lower.contains("-sdh"),
        is_forced: lower.contains("-forced"),
    })
}

/// `Search`'s filters, order and mapping over every page's results.
///
/// A result is kept when its first file has an id that an automated search
/// has not found empty (`BadSubtitleFilter`), when it is for the item's own
/// feature (`MediaFilter`: the content type, an episode's season and number,
/// a movie's IMDb id when it has one), and, for a perfect-match search, when
/// it matches the file's hash (`MatchFilter`). The results are ordered by hash
/// match, download count, rating and trusted uploader, and each becomes one
/// candidate.
///
/// Each candidate's `id` is the provider-local id ([`build_subtitle_id`]) of
/// the result's first file; the subtitle manager namespaces it with the
/// provider's MD5 id, as upstream `SubtitleManager.Normalize` does. As in the
/// plugin, the language stamped on the candidate and into its id is the
/// CALLER's 3-letter code (`request.Language`), never the API's own tag: the
/// search was already filtered by it, and the API's tags (`pt-BR`, `zh-CN`)
/// carry a `-` that would break the id.
fn map_search(
    items: Vec<SearchItem>,
    request: &SubtitleSearchRequest,
    imdb_id: i64,
    bad_ids: &HashSet<i64>,
) -> Vec<RemoteSubtitleInfo> {
    let episode = request.content_type == SubtitleMediaType::Episode;
    let feature_type = if episode { "Episode" } else { "Movie" };
    let mut kept: Vec<(i64, SearchAttributes)> = items
        .into_iter()
        .filter_map(|item| {
            let attrs = item.attributes;
            let file_id = attrs.files.first().and_then(|file| file.file_id)?;
            if request.is_automated && bad_ids.contains(&file_id) {
                return None;
            }
            let details = attrs.feature_details.as_ref()?;
            let own_feature = details.feature_type.as_deref() == Some(feature_type)
                && if episode {
                    details.season_number == request.parent_index_number
                        && details.episode_number == request.index_number
                } else {
                    imdb_id == 0 || details.imdb_id == Some(imdb_id)
                };
            let matched =
                request.is_perfect_match != Some(true) || attrs.moviehash_match.unwrap_or(false);
            (own_feature && matched).then_some((file_id, attrs))
        })
        .collect();
    kept.sort_by(|(_, a), (_, b)| {
        b.moviehash_match
            .unwrap_or(false)
            .cmp(&a.moviehash_match.unwrap_or(false))
            .then(
                b.download_count
                    .unwrap_or(0)
                    .cmp(&a.download_count.unwrap_or(0)),
            )
            .then(
                b.ratings
                    .unwrap_or(0.0)
                    .total_cmp(&a.ratings.unwrap_or(0.0)),
            )
            .then(b.from_trusted.cmp(&a.from_trusted))
    });
    kept.into_iter()
        .map(|(file_id, attrs)| RemoteSubtitleInfo {
            id: Some(build_subtitle_id(&request.language, &attrs, file_id)),
            provider_name: Some(PLUGIN_NAME.to_owned()),
            three_letter_iso_language_name: Some(request.language.clone()),
            name: attrs.release,
            format: Some("srt".to_owned()),
            author: attrs.uploader.and_then(|uploader| uploader.name),
            comment: attrs.comments,
            date_created: attrs.upload_date,
            community_rating: Some(attrs.ratings.unwrap_or(0.0)),
            frame_rate: Some(attrs.fps.unwrap_or(0.0)),
            download_count: Some(attrs.download_count.unwrap_or(0)),
            is_hash_match: attrs.moviehash_match,
            ai_translated: attrs.ai_translated,
            machine_translated: attrs.machine_translated,
            forced: attrs.foreign_parts_only,
            hearing_impaired: attrs.hearing_impaired,
        })
        .collect()
}

/// The item's IMDb number, as the plugin reads it (`long.TryParse` of the id
/// without its leading `t`s), or `0` when it has none.
fn imdb_number(imdb_id: Option<&str>) -> i64 {
    imdb_id
        .and_then(|id| id.trim_start_matches('t').trim().parse().ok())
        .unwrap_or(0)
}

/// `Search`'s parameters: the language, the content `type`, the file's hash
/// (and `moviehash_match=only` for a perfect match), then the IMDb id when
/// the item has one, or else, unless only hash matches are wanted, the
/// file's name and an episode's numbers.
fn search_options(
    request: &SubtitleSearchRequest,
    language: String,
    hash: Option<String>,
    imdb_id: i64,
    media_path: &str,
) -> Vec<(&'static str, String)> {
    let episode = request.content_type == SubtitleMediaType::Episode;
    let content_type = if episode { "episode" } else { "movie" };
    let mut options = vec![("languages", language), ("type", content_type.to_owned())];
    if let Some(hash) = hash {
        options.push(("moviehash", hash));
        if request.is_perfect_match == Some(true) {
            options.push(("moviehash_match", "only".to_owned()));
        }
    }
    if imdb_id != 0 {
        options.push(("imdb_id", imdb_id.to_string()));
        return options;
    }
    // `moviehash_match=only` makes the API ignore them, and sending them only
    // hurts its caching (jellyfin-plugin-opensubtitles `d2bd9d1`).
    if request.is_perfect_match == Some(true) {
        return options;
    }
    // `Path.GetFileName`: after the platform's last separator.
    let file_name = media_path
        .rsplit(std::path::is_separator)
        .next()
        .unwrap_or(media_path);
    options.push(("query", file_name.to_owned()));
    if episode {
        options.extend(
            request
                .parent_index_number
                .map(|n| ("season_number", n.to_string())),
        );
        options.extend(
            request
                .index_number
                .map(|n| ("episode_number", n.to_string())),
        );
    }
    options
}

/// `RequestHandler.AddQueryString`: `path` with `params` sorted by name, each
/// name and value lowercased (`ToLowerInvariant`) and encoded as
/// `HttpUtility.UrlEncode` encodes it.
fn add_query_string(path: &str, params: &[(&str, String)]) -> String {
    use ferrofin_util::string_extensions::lower_invariant;
    if params.is_empty() {
        return path.to_owned();
    }
    let mut sorted: Vec<_> = params.iter().collect();
    sorted.sort_by_key(|(name, _)| *name);
    let pairs: Vec<String> = sorted
        .into_iter()
        .map(|(name, value)| {
            format!(
                "{}={}",
                url_encode(&lower_invariant(name)),
                url_encode(&lower_invariant(value)),
            )
        })
        .collect();
    format!("{path}?{}", pairs.join("&"))
}

/// `HttpUtility.UrlEncode`: the UTF-8 bytes, with a space as `+`, ASCII
/// letters, digits and `-_.!*()` as they are, and every other byte as `%xx`
/// in lowercase hex.
fn url_encode(text: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b' ' => encoded.push('+'),
            b'a'..=b'z'
            | b'A'..=b'Z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'*'
            | b'('
            | b')' => encoded.push(char::from(byte)),
            _ => {
                let _ = write!(encoded, "%{byte:02x}");
            }
        }
    }
    encoded
}

/// The OpenSubtitles-backed subtitle provider.
pub struct OpenSubtitlesProvider {
    http: reqwest::Client,
    /// The download link's client: refuses the private destinations the
    /// server's `subtitle_private_http_allow` does not list.
    link_http: GuardedHttp,
    /// Every OpenSubtitles request's pacing, retries and `426` latch
    /// (the plugin's `ClientSideRateLimitedHandler`).
    api: RateLimitedHandler,
    plugins: Arc<dyn PluginManager>,
    base_url: String,
    /// Held across a login, so concurrent searches and downloads share one.
    state: tokio::sync::Mutex<DownloadState>,
    /// How many times the plugin's settings were saved
    /// ([`configuration_changed`](Self::configuration_changed)).
    config_saves: AtomicU64,
    /// The language codes the API searches, read once (the plugin's
    /// `_languages`).
    languages: tokio::sync::Mutex<Vec<String>>,
    /// The files whose link served an empty subtitle, which automated
    /// searches skip (the plugin's `_badSubtitleIds`).
    bad_subtitle_ids: std::sync::Mutex<HashSet<i64>>,
    /// When a search last said it was rate limited (the plugin's
    /// `_lastSearchRatelimitLog`).
    search_limit_logged: std::sync::Mutex<Option<std::time::Instant>>,
}

impl std::fmt::Debug for OpenSubtitlesProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenSubtitlesProvider")
            .finish_non_exhaustive()
    }
}

impl OpenSubtitlesProvider {
    /// Builds the provider, reading its credentials from the plugin config
    /// store. Its download links may reach no private address until
    /// [`with_link_destinations`](Self::with_link_destinations) lists some.
    #[must_use]
    pub fn new(plugins: Arc<dyn PluginManager>) -> Self {
        Self {
            http: crate::http_client::client(),
            link_http: Self::link_http(PrivateAllowList::default()),
            api: RateLimitedHandler::default(),
            plugins,
            base_url: API_BASE.to_owned(),
            state: tokio::sync::Mutex::new(DownloadState::default()),
            config_saves: AtomicU64::new(0),
            languages: tokio::sync::Mutex::new(Vec::new()),
            bad_subtitle_ids: std::sync::Mutex::new(HashSet::new()),
            search_limit_logged: std::sync::Mutex::new(None),
        }
    }

    /// Lets the download links reach the private hosts and networks `allowed`
    /// lists (`subtitle_private_http_allow`); every other private address
    /// stays refused, on the link and on every redirect from it.
    #[must_use]
    pub fn with_link_destinations(mut self, allowed: PrivateAllowList) -> Self {
        self.link_http = Self::link_http(allowed);
        self
    }

    /// The download links' client under `allowed`, through the environment's
    /// proxy if it configures one.
    fn link_http(allowed: PrivateAllowList) -> GuardedHttp {
        GuardedHttp::with_environment_proxy(Arc::new(allowed), &LINK_FETCH)
    }

    /// Overrides the REST endpoint for local integration tests.
    #[must_use]
    pub fn with_base_url(mut self, base_url: &str) -> Self {
        base_url
            .trim_end_matches('/')
            .clone_into(&mut self.base_url);
        self
    }

    /// Loads the current dashboard-configured credentials.
    async fn config(&self) -> Result<OpenSubtitlesConfig, ServiceError> {
        let bytes = self.plugins.get_plugin_configuration(PLUGIN_ID).await?;
        Ok(serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// `OpenSubtitlesApi.LogInAsync`: the login reply, or why there is none.
    async fn login_reply(&self, cfg: &OpenSubtitlesConfig) -> Result<LoginResponse, LoginFailure> {
        let resp = self
            .http
            .post(format!("{}/login", self.base_url))
            .header("Api-Key", cfg.effective_api_key())
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, ACCEPT_ANY)
            .json(&LoginRequest {
                username: &cfg.username,
                password: cfg.password.expose_secret(),
            })
            .send_handled(&self.api)
            .await
            .map_err(|e| LoginFailure::Request(request_err(e)))?;
        let status = resp.status();
        if !status.is_success() {
            let body = failed_reply_body(resp).await;
            return Err(LoginFailure::Rejected { status, body });
        }
        resp.counted_json()
            .await
            .map_err(|e| LoginFailure::Request(body_err(e)))
    }

    /// `OpenSubtitlesApi.LogOutAsync`: ends the session `token` opened. Best
    /// effort: the login it follows already answered the question.
    async fn logout(&self, cfg: &OpenSubtitlesConfig, token: &str) {
        let result = self
            .http
            .delete(format!("{}/logout", self.base_url))
            .header("Api-Key", cfg.effective_api_key())
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, ACCEPT_ANY)
            .bearer_auth(token)
            .send_handled(&self.api)
            .await;
        match result {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => tracing::debug!(status = %resp.status(), "OpenSubtitles logout refused"),
            Err(error) => {
                tracing::debug!(error = %request_err(error), "OpenSubtitles logout failed");
            }
        }
    }

    /// Forgets the login and the login backoff, as the plugin's
    /// `ConfigurationChanged` does (`OpenSubtitlesAuthenticator.Reset`): the
    /// next search or download logs in again. The composition root calls it
    /// for every save of the plugin's settings.
    pub fn configuration_changed(&self) {
        self.config_saves.fetch_add(1, Ordering::SeqCst);
    }

    /// The shared state, reset first when the settings were saved since it
    /// was last locked ([`configuration_changed`](Self::configuration_changed)).
    async fn lock_state(&self) -> tokio::sync::MutexGuard<'_, DownloadState> {
        let mut state = self.state.lock().await;
        let saves = self.config_saves.load(Ordering::SeqCst);
        if state.config_saves != saves {
            state.config_saves = saves;
            state.session = None;
            state.failures = 0;
            state.next_attempt = None;
        }
        state
    }

    /// `OpenSubtitlesAuthenticator.GetLoginAsync`: the session's token for
    /// `cfg`'s account, logging in when the session is not that account's or
    /// is due for renewal, then reading the account's quota (`LoadUserInfo`).
    ///
    /// `None` without a login: the account is marked `CredentialsInvalid`, a
    /// failed login's backoff has not passed, or this login failed
    /// ([`login_failed`](Self::login_failed)). A request that fails to reach
    /// the API is an error. The caller has checked that `cfg` has an account.
    async fn login(
        &self,
        state: &mut DownloadState,
        cfg: &OpenSubtitlesConfig,
    ) -> Result<Option<SecretString>, ServiceError> {
        if let Some(session) = state
            .session
            .as_ref()
            .filter(|session| session.belongs_to(cfg) && session.is_live())
        {
            return Ok(Some(session.token.clone()));
        }
        if cfg.credentials_invalid {
            tracing::debug!(
                "skipping the OpenSubtitles login: the credentials are invalid, update them in \
                 the plugin settings"
            );
            return Ok(None);
        }
        if let Some(next_attempt) = state
            .next_attempt
            .filter(|next_attempt| chrono::Utc::now() < *next_attempt)
        {
            tracing::debug!(%next_attempt, "skipping the OpenSubtitles login after a failed one");
            return Ok(None);
        }
        let (token, user) = match self.login_reply(cfg).await {
            Ok(reply) if !reply.token.trim().is_empty() => (reply.token, reply.user),
            // A token-less reply counts as a failed login.
            Ok(_) => {
                self.login_failed(state, cfg, reqwest::StatusCode::OK, "")
                    .await;
                return Ok(None);
            }
            Err(LoginFailure::Rejected { status, body }) => {
                self.login_failed(state, cfg, status, &body).await;
                return Ok(None);
            }
            Err(LoginFailure::Request(error)) => return Err(error),
        };
        let now = chrono::Utc::now();
        let renew_at = renew_at(token_expiry(&token), now);
        let token = SecretString::from(token);
        state.failures = 0;
        state.next_attempt = None;
        state.session = Some(Session {
            username: cfg.username.clone(),
            password: cfg.password.clone(),
            api_key: SecretString::from(cfg.effective_api_key().to_owned()),
            token: token.clone(),
            renew_at,
            // `LoginInfo.User` starts as the login reply's account, which
            // carries no quota yet; the read below replaces it.
            quota: user.map(|_| UserQuota::default()),
        });
        self.update_user_info(state, cfg).await?;
        let limit_reset = state
            .session
            .as_ref()
            .and_then(|session| session.quota.as_ref())
            .and_then(|quota| quota.reset_time);
        tracing::debug!(?limit_reset, %renew_at, "logged in to OpenSubtitles");
        Ok(Some(token))
    }

    /// `OnLoginFailed`: a login refused with `status` and `body`. A refusal
    /// of the account itself (a 401, or a 400 for an e-mail address given as
    /// the username) marks the credentials invalid; a `426 Upgrade Required`
    /// leaves things as they are; any other failure waits [`login_backoff`]
    /// before the next login.
    async fn login_failed(
        &self,
        state: &mut DownloadState,
        cfg: &OpenSubtitlesConfig,
        status: reqwest::StatusCode,
        body: &str,
    ) {
        if status == reqwest::StatusCode::UNAUTHORIZED
            || (status == reqwest::StatusCode::BAD_REQUEST && cfg.username.contains('@'))
        {
            return self
                .mark_credentials_invalid(state, cfg, status, body)
                .await;
        }
        if status == reqwest::StatusCode::UPGRADE_REQUIRED {
            return;
        }
        state.failures = state.failures.saturating_add(1);
        let backoff = login_backoff(state.failures);
        state.next_attempt = Some(chrono::Utc::now() + backoff);
        tracing::error!(
            code = %status_name(status),
            body,
            backoff_secs = backoff.num_seconds(),
            "OpenSubtitles login failed; retrying after the backoff"
        );
    }

    /// `MarkCredentialsInvalid`: drops the session and saves
    /// `CredentialsInvalid` into the plugin's settings, so no login is tried
    /// with `cfg`'s account until the settings are saved again.
    async fn mark_credentials_invalid(
        &self,
        state: &mut DownloadState,
        cfg: &OpenSubtitlesConfig,
        status: reqwest::StatusCode,
        body: &str,
    ) {
        tracing::error!(
            code = %status_name(status),
            body,
            "OpenSubtitles login failed due to invalid credentials, invalidating them until \
             they're updated in the plugin settings"
        );
        state.session = None;
        self.save_credentials_invalid(cfg, true).await;
    }

    /// Saves `CredentialsInvalid` as `invalid` into the plugin's settings,
    /// while they still name `cfg`'s account (a save for another account since
    /// is left as it is). A failed save is logged: the login's outcome stands.
    async fn save_credentials_invalid(&self, cfg: &OpenSubtitlesConfig, invalid: bool) {
        let saved = async {
            let stored = self.plugins.get_plugin_configuration(PLUGIN_ID).await?;
            let current: OpenSubtitlesConfig = serde_json::from_slice(&stored).unwrap_or_default();
            let Ok(serde_json::Value::Object(mut settings)) = serde_json::from_slice(&stored)
            else {
                return Ok(());
            };
            if current.credentials_invalid == invalid || !current.same_account(cfg) {
                return Ok(());
            }
            settings.insert("CredentialsInvalid".to_owned(), invalid.into());
            let bytes = serde_json::to_vec(&settings)
                .map_err(|e| ServiceError::backend(format!("serialize the settings: {e}")))?;
            self.plugins
                .set_plugin_configuration(PLUGIN_ID, bytes)
                .await
        };
        if let Err(error) = saved.await {
            tracing::warn!(%error, invalid, "could not save OpenSubtitles' CredentialsInvalid");
        }
    }

    /// `LoadUserInfo`: reads the session's quota and its reset time, and
    /// says whether it could. A refused or unreadable reply leaves both as
    /// they were, as upstream.
    async fn update_user_info(
        &self,
        state: &mut DownloadState,
        cfg: &OpenSubtitlesConfig,
    ) -> Result<bool, ServiceError> {
        let Some(session) = state.session.as_mut() else {
            return Ok(false);
        };
        let response = self
            .http
            .get(format!("{}/infos/user", self.base_url))
            .header("Api-Key", cfg.effective_api_key())
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, ACCEPT_ANY)
            .bearer_auth(session.token.expose_secret())
            .send_handled(&self.api)
            .await
            .map_err(request_err)?;
        let status = response.status();
        if !status.is_success() {
            tracing::debug!(%status, "OpenSubtitles refused the quota read");
            return Ok(false);
        }
        let body = response.counted_bytes().await.map_err(body_err)?;
        let Ok(info) = serde_json::from_slice::<UserInfoResponse>(&body) else {
            tracing::debug!("OpenSubtitles sent an unreadable quota");
            return Ok(false);
        };
        session.quota = info.data;
        Ok(true)
    }

    /// The start of `GetSubtitlesInternal`: while the session's quota is
    /// spent, no download is tried, until its reset time has passed and a
    /// fresh read of the quota shows downloads left.
    ///
    /// Past the reset time, a session whose token has expired, or whose
    /// quota read is refused, is dropped instead, so the login that follows
    /// reads the quota afresh. Upstream re-reads with the stale token, which a
    /// refusal leaves spent until a later `Login` (a search's, once the token
    /// has expired) replaces the session.
    async fn ensure_quota(
        &self,
        state: &mut DownloadState,
        cfg: &OpenSubtitlesConfig,
    ) -> Result<(), ServiceError> {
        let spent = |state: &DownloadState| {
            state
                .session
                .as_ref()
                .is_some_and(|session| session.belongs_to(cfg) && session.quota_spent())
        };
        if !spent(state) {
            return Ok(());
        }
        // No reset time known (a quota spent by a download whose account was
        // never read, or read without one) counts as passed: upstream's
        // `ResetTime` is then `default(DateTime)`.
        if state
            .account_quota(cfg)
            .and_then(|quota| quota.reset_time)
            .is_none_or(|reset| reset < chrono::Utc::now())
        {
            tracing::debug!("OpenSubtitles quota reset time passed; reading the quota again");
            let live = state.session.as_ref().is_some_and(Session::is_live);
            if !live || !self.update_user_info(state, cfg).await? {
                state.session = None;
                return Ok(());
            }
            if !spent(state) {
                return Ok(());
            }
        }
        Err(download_limit_reached())
    }

    /// The start of `Search`: an account logs in, or reuses its session,
    /// before every search, and an automated search goes on only while the
    /// account has downloads left.
    ///
    /// Without a login (`GetLoginAsync`'s `null`) an automated search finds
    /// nothing and a manual one searches on the key alone, as the search
    /// needs no token. With no account at all upstream's `GetLoginAsync`
    /// throws, and a manual search on an API key alone still searches here
    /// (gl-808).
    async fn may_search(
        &self,
        request: &SubtitleSearchRequest,
        cfg: &OpenSubtitlesConfig,
    ) -> Result<bool, ServiceError> {
        let without_login = || {
            if request.is_automated {
                tracing::debug!(item_id = %request.item_id, "no OpenSubtitles login; automated search skipped");
            }
            Ok(!request.is_automated)
        };
        if !cfg.has_account() {
            return without_login();
        }
        let mut state = self.lock_state().await;
        if self.login(&mut state, cfg).await?.is_none() {
            return without_login();
        }
        if !request.is_automated || !state.session.as_ref().is_some_and(Session::quota_spent) {
            return Ok(true);
        }
        if state
            .limit_logged
            .is_none_or(|logged| logged.elapsed() > LIMIT_LOG_INTERVAL)
        {
            tracing::info!(
                "OpenSubtitles daily download limit reached; automated searches find nothing"
            );
            state.limit_logged = Some(std::time::Instant::now());
        }
        Ok(false)
    }

    /// `GetLanguage`: the search's `languages` value. It is the request's
    /// two-letter code, with the regioned tags the plugin uses for bare `zh`
    /// and `pt`, spelled as the API's language list spells it; a regioned
    /// code the list lacks falls back to its language. `None` for a language
    /// with no two-letter code or one the list lacks, which upstream refuses
    /// with an exception.
    ///
    /// The list is read once and kept; a failed read fails the search, and
    /// the next search reads it again.
    async fn search_language(
        &self,
        request: &SubtitleSearchRequest,
        cfg: &OpenSubtitlesConfig,
    ) -> Result<Option<String>, ServiceError> {
        let mut code = match request.two_letter_iso_language_name.as_deref() {
            Some("zh") => "zh-CN",
            Some("pt") => "pt-PT",
            Some(code) if !code.is_empty() => code,
            _ => return Ok(None),
        };
        let mut languages = self.languages.lock().await;
        if languages.is_empty() {
            *languages = self.language_list(cfg).await?;
        }
        loop {
            if let Some(found) = languages
                .iter()
                .find(|listed| listed.eq_ignore_ascii_case(code))
            {
                return Ok(Some(found.clone()));
            }
            // Not rewritten again: upstream's recursion would turn `pt` back
            // into `pt-PT` forever when the list lacks it.
            let Some((language, _)) = code.split_once('-') else {
                return Ok(None);
            };
            code = language;
        }
    }

    /// `OpenSubtitlesApi.GetLanguageList`: the language codes the API
    /// searches.
    async fn language_list(&self, cfg: &OpenSubtitlesConfig) -> Result<Vec<String>, ServiceError> {
        let response = self
            .http
            .get(format!("{}/infos/languages", self.base_url))
            .header("Api-Key", cfg.effective_api_key())
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, ACCEPT_ANY)
            .send_handled(&self.api)
            .await
            .map_err(request_err)?;
        let status = response.status();
        let list = if status.is_success() {
            response
                .counted_json::<LanguageList>()
                .await
                .map_err(body_err)?
                .data
        } else {
            None
        };
        let list = list.ok_or_else(|| {
            ServiceError::backend(format!("Failed to get language list: {status}"))
        })?;
        Ok(list
            .into_iter()
            .filter_map(|language| language.language_code)
            .filter(|code| !code.trim().is_empty())
            .collect())
    }

    /// `OpenSubtitlesApi.SearchSubtitlesAsync`: every page's results, the
    /// pages after the first asked for by `page`.
    async fn search_pages(
        &self,
        cfg: &OpenSubtitlesConfig,
        options: &[(&str, String)],
    ) -> Result<Vec<SearchItem>, ServiceError> {
        let mut items = Vec::new();
        let mut current = 1;
        let mut last = None;
        loop {
            let mut params = options.to_vec();
            if current > 1 {
                params.push(("page", current.to_string()));
            }
            let response = self
                .http
                .get(format!(
                    "{}{}",
                    self.base_url,
                    add_query_string("/subtitles", &params)
                ))
                .header("Api-Key", cfg.effective_api_key())
                .header(reqwest::header::USER_AGENT, USER_AGENT)
                .header(reqwest::header::ACCEPT, ACCEPT_ANY)
                .send_handled(&self.api)
                .await
                .map_err(request_err)?;
            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                // Every page's results are dropped, as the plugin's `Search` drops them.
                self.search_rate_limited(response).await;
                return Ok(Vec::new());
            }
            if !response.status().is_success() {
                return Err(ServiceError::backend(format!(
                    "OpenSubtitles search failed: HTTP {}",
                    response.status()
                )));
            }
            let page: SearchResponse = response.counted_json().await.map_err(body_err)?;
            if page.total_pages == 0 {
                break;
            }
            let last = *last.get_or_insert(page.total_pages);
            let next = page.page.saturating_add(1);
            // A page that does not move on ends the search; upstream would
            // ask for it again forever.
            if next <= current {
                break;
            }
            items.extend(page.data);
            if next > last {
                break;
            }
            current = next;
        }
        Ok(items)
    }

    /// `Search`'s rate-limited reply (jellyfin-plugin-opensubtitles `0f420c3`):
    /// the search finds nothing, and says so at most once a
    /// [`LIMIT_LOG_INTERVAL`] however many videos a run searches. The 429 is
    /// the API's, or the rate limiter's own while its backoff runs.
    async fn search_rate_limited(&self, response: reqwest::Response) {
        {
            let mut logged = self
                .search_limit_logged
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if logged.is_some_and(|logged| logged.elapsed() <= LIMIT_LOG_INTERVAL) {
                return;
            }
            *logged = Some(std::time::Instant::now());
        }
        let reply = failed_reply_body(response).await;
        tracing::warn!(%reply, "OpenSubtitles search rate limited, returning no results");
    }

    /// `OpenSubtitlesApi.GetSubtitleLinkAsync`: asks for `file_id`'s one-time
    /// download link, and returns the reply's status, its `x-reason` header
    /// and its body.
    async fn request_download(
        &self,
        cfg: &OpenSubtitlesConfig,
        token: &SecretString,
        file_id: i64,
        format: &str,
    ) -> Result<(reqwest::StatusCode, Option<String>, Vec<u8>), ServiceError> {
        let response = self
            .http
            .post(format!("{}/download", self.base_url))
            .header("Api-Key", cfg.effective_api_key())
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, ACCEPT_ANY)
            .bearer_auth(token.expose_secret())
            .json(&DownloadRequest {
                file_id,
                sub_format: format.to_owned(),
            })
            .send_handled(&self.api)
            .await
            .map_err(request_err)?;
        let status = response.status();
        let reason = reason_header(&response);
        let body = response.counted_bytes().await.map_err(body_err)?;
        Ok((status, reason, body))
    }

    /// The subtitle file at `link`, a destination OpenSubtitles chose: vetted
    /// on every hop (gl-1160), sent with `api_key` on every hop, as the
    /// plugin's `RequestHandler` sends it and `HttpClient` keeps it on
    /// redirects (gl-2132), and read as the plugin reads it
    /// ([`read_as_string`]). Any status but `200`, or an empty file, fails
    /// the download (`GetSubtitlesInternal`). An empty `200` is most likely
    /// broken at OpenSubtitles, so automated searches skip `file_id` from
    /// then on. The messages never name the link, a one-time capability URL
    /// (LOGGING.md §5).
    async fn download_link(
        &self,
        link: &str,
        file_id: i64,
        api_key: &str,
    ) -> Result<Vec<u8>, ServiceError> {
        // Each hop goes through the handler, as the guard follows redirects
        // itself; upstream's handler sees only the last, so a redirect here
        // also takes a place in the window.
        let response = self
            .link_http
            .send_with(link, |request| {
                request.header("Api-Key", api_key).send_handled(&self.api)
            })
            .await
            .map_err(link_err)?
            .response;
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let content = response.counted_bytes().await.map_err(body_err)?;
        let text = read_as_string(&content, content_type.as_deref())?;
        let blank = text.as_deref().map_or_else(
            || String::from_utf8_lossy(&content).trim().is_empty(),
            |text| text.trim().is_empty(),
        );
        if status != reqwest::StatusCode::OK || blank {
            let mut message = format!(
                "Subtitle with Id {file_id} could not be downloaded: {}",
                status_name(status)
            );
            if status == reqwest::StatusCode::OK {
                self.bad_subtitle_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(file_id);
                message.push_str(
                    " - this is most likely a broken subtitle, report at \
                     opensubtitles.com/contact and make sure to include the id",
                );
            }
            return Err(ServiceError::backend(message));
        }
        Ok(text.map_or(content, String::into_bytes))
    }

    /// Validates the supplied credentials by attempting a login, then logs the
    /// session it opened out again and reports the account's allowed downloads
    /// (the plugin's `ValidateLoginInfo`).
    ///
    /// A login that works clears `CredentialsInvalid` when the settings name
    /// that account, as validation cleared Ferrofin's refusal before it was
    /// saved; upstream leaves the flag to its settings page's save.
    ///
    /// # Errors
    /// Returns [`ServiceError::Unauthorized`] with upstream's message if the
    /// credentials are rejected, or [`ServiceError::Backend`] on a transport
    /// error.
    pub async fn validate_config(
        &self,
        cfg: &OpenSubtitlesConfig,
    ) -> Result<ProviderLogin, ServiceError> {
        if !cfg.is_configured() {
            return Err(ServiceError::invalid_input(
                "OpenSubtitles account or API key is not configured",
            ));
        }
        match self.login_reply(cfg).await {
            Ok(reply) => {
                self.logout(cfg, &reply.token).await;
                self.save_credentials_invalid(cfg, false).await;
                Ok(ProviderLogin {
                    allowed_downloads: reply
                        .user
                        .and_then(|user| user.allowed_downloads)
                        .unwrap_or(0),
                })
            }
            Err(LoginFailure::Rejected { status, body }) => Err(ServiceError::unauthorized(
                rejected_login_message(status, &body),
            )),
            Err(LoginFailure::Request(error)) => Err(error),
        }
    }
}

/// `ValidateLoginInfo`'s message for a rejected login: the status and, under
/// 150 characters, the body; or the body's own `message`, with the shared
/// key's refusal reworded.
///
/// The status is named by its reason phrase run together, which is how
/// .NET's `HttpStatusCode` prints the codes `/login` answers with (400, 401,
/// 403, 429, 5xx); a few rarer ones differ (`PayloadTooLarge` against
/// `RequestEntityTooLarge`, say).
///
/// Upstream deserializes any body containing `message":` and fails the
/// request (a 500) when it is not JSON after all, or answers
/// `{"Message": null}` when the JSON has no `message`; both keep the status
/// message here.
fn rejected_login_message(status: reqwest::StatusCode, body: &str) -> String {
    if status == reqwest::StatusCode::UPGRADE_REQUIRED {
        return UPGRADE_REQUIRED.to_owned();
    }
    if body.contains("message\":")
        && let Ok(ErrorReply {
            message: Some(message),
        }) = serde_json::from_str(body)
    {
        return if message == "You cannot consume this service" {
            "Invalid API key provided".to_owned()
        } else {
            message
        };
    }
    let code = status_name(status);
    if body.encode_utf16().count() < 150 {
        format!("{code} - {body}")
    } else {
        code
    }
}

/// A failed reply's body as `ApiResponse` reads it: a blank one gives way
/// to its `x-reason`.
async fn failed_reply_body(response: reqwest::Response) -> String {
    let reason = reason_header(&response);
    let body = response.counted_text().await.unwrap_or_default();
    match reason {
        Some(reason) if body.trim().is_empty() && !reason.trim().is_empty() => reason,
        _ => body,
    }
}

/// A reply's `x-reason` header, which the API (and the rate limiter's
/// answers given without sending) explain a refusal in.
fn reason_header(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get("x-reason")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// `status` as C# formats an `HttpStatusCode` into the plugin's messages: the
/// enum member's name, or the number for a code the enum does not name.
// shortcut: a code with two members (300–303, 307, 422) takes the reason
// phrase's spelling; the plugin's messages show it only for a redirect, which
// is followed, or a 422, which OpenSubtitles is not known to send.
fn status_name(status: reqwest::StatusCode) -> String {
    match status.as_u16() {
        413 => "RequestEntityTooLarge".to_owned(),
        414 => "RequestUriTooLong".to_owned(),
        416 => "RequestedRangeNotSatisfiable".to_owned(),
        505 => "HttpVersionNotSupported".to_owned(),
        418 => "418".to_owned(),
        _ => status.canonical_reason().map_or_else(
            || status.as_u16().to_string(),
            |reason| reason.replace([' ', '-', '\''], ""),
        ),
    }
}

/// The subtitle as the plugin reads it (`HttpContent.ReadAsStringAsync`, then
/// `Encoding.UTF8.GetBytes`): in the `Content-Type` charset, its own
/// byte-order mark dropped, or else the encoding a byte-order mark names, or
/// else UTF-8, and handed on as UTF-8. `None` when the bytes are not valid in
/// that encoding: .NET writes U+FFFD for them, and the file is kept as sent
/// instead, so the subtitle reader's charset detection can still read it
/// (owner rule 2026-11-11: parity never removes working behaviour).
///
/// # Errors
/// A charset no encoding answers to, .NET's `InvalidOperationException`.
// shortcut: no UTF-32 (encoding_rs has none, and no subtitle source serves it):
// its charset fails as unknown, and its byte-order mark reads as UTF-16LE's.
fn read_as_string(body: &[u8], content_type: Option<&str>) -> Result<Option<String>, ServiceError> {
    use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
    let charset = content_type.and_then(|value| {
        value.split(';').skip(1).find_map(|parameter| {
            let (name, value) = parameter.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("charset")
                .then(|| value.trim())
        })
    });
    let (encoding, bom) = match charset {
        Some(label) => {
            // `ReadBufferAsString` removes at most one pair of quotes.
            let label = label
                .strip_prefix('"')
                .and_then(|label| label.strip_suffix('"'))
                .unwrap_or(label);
            let encoding = Encoding::for_label(label.as_bytes()).ok_or_else(|| {
                ServiceError::backend(
                    "The character set provided in ContentType is invalid. Cannot read content \
                     as string using an invalid character set.",
                )
            })?;
            let bom = Encoding::for_bom(body)
                .filter(|(found, _)| *found == encoding)
                .map_or(0, |(_, length)| length);
            (encoding, bom)
        }
        None => Encoding::for_bom(body).unwrap_or((UTF_8, 0)),
    };
    let body = &body[bom..];
    if [UTF_8, UTF_16LE, UTF_16BE].contains(&encoding) {
        let (text, malformed) = encoding.decode_without_bom_handling(body);
        return Ok((!malformed).then(|| text.into_owned()));
    }
    let mut text = String::new();
    ferrofin_util::code_page::Decoder::declared(encoding).decode(body, true, &mut text);
    Ok(Some(text))
}

/// OpenSubtitles' hash: file size plus the little-endian 64-bit words in
/// the first and last 64 KiB, with wrapping addition (including overlap).
///
/// `None` for a file under 64 KiB, which has no hash.
///
/// # Errors
/// The file cannot be read.
pub async fn movie_hash(path: &str) -> std::io::Result<Option<String>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    if size < 65_536 {
        return Ok(None);
    }
    let mut hash = size;
    let mut buffer = vec![0u8; 65_536];
    for offset in [0, size - 65_536] {
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        file.read_exact(&mut buffer).await?;
        for word in buffer.as_chunks::<8>().0 {
            hash = hash.wrapping_add(u64::from_le_bytes(*word));
        }
    }
    Ok(Some(format!("{hash:016x}")))
}

/// Maps a transport / response-decode error to a backend [`ServiceError`],
/// preserving the underlying [`reqwest::Error`] as the source chain.
fn request_err(error: RequestError) -> ServiceError {
    match error {
        RequestError::Http(error) => net_err(error),
        other => ServiceError::backend(other.to_string()),
    }
}

/// Why the download link gave no response. A refusal names the setting but
/// not the host or its address, which the client has no use for: the log
/// line of the refusal carries them for the admin.
fn link_err(error: SendError) -> ServiceError {
    match error {
        SendError::Refused => ServiceError::backend(
            "OpenSubtitles download link refused: it is at a private address, which subtitle \
             downloads may not reach unless subtitle_private_http_allow lists it",
        ),
        SendError::Request(error) => request_err(error),
        SendError::Failed(reason) => {
            ServiceError::backend(format!("OpenSubtitles download link not fetched: {reason}"))
        }
    }
}

fn net_err(e: reqwest::Error) -> ServiceError {
    ProvidersError::http("OpenSubtitles request failed", e).into()
}

fn body_err(e: BodyError) -> ServiceError {
    match e {
        BodyError::Read(e) => net_err(e),
        BodyError::TooLarge => {
            ServiceError::backend("OpenSubtitles sent more than image_download_max_mb")
        }
        BodyError::Decode(e) => ServiceError::backend(format!("OpenSubtitles request failed: {e}")),
    }
}

/// The plugin's `RateLimitExceededException`.
fn download_limit_reached() -> ServiceError {
    ServiceError::backend_source(RateLimitExceeded(
        "OpenSubtitles download limit reached".to_owned(),
    ))
}

/// A refused `/download`, with the API's reply unless it is an HTML page
/// (`GetSubtitlesInternal`'s `[html]`). A blank reply gives way to the
/// `x-reason` header, as `ApiResponse` does.
fn invalid_download_response(
    file_id: i64,
    status: reqwest::StatusCode,
    body: &[u8],
    reason: Option<&str>,
) -> ServiceError {
    let mut body = String::from_utf8_lossy(body);
    if let Some(reason) = reason.filter(|reason| !reason.trim().is_empty())
        && body.trim().is_empty()
    {
        body = reason.to_owned().into();
    }
    let body = if body.to_ascii_lowercase().contains("<html") {
        "[html]".into()
    } else {
        body
    };
    ServiceError::backend(format!(
        "Invalid response for file {file_id}: {}\n\n{body}",
        status_name(status)
    ))
}

/// `UpdateResetTime`: the API's reset times wander by a second or two, so a
/// time within two seconds of the known one is not a change.
fn update_reset_time(quota: &mut UserQuota, reset: chrono::DateTime<chrono::Utc>) {
    if quota
        .reset_time
        .is_some_and(|known| (known - reset).num_milliseconds().abs() <= 2_000)
    {
        return;
    }
    quota.reset_time = Some(reset);
    tracing::debug!(limit_reset = %reset, "OpenSubtitles quota reset time updated");
}

#[async_trait]
impl SubtitleProvider for OpenSubtitlesProvider {
    fn name(&self) -> &'static str {
        PLUGIN_NAME
    }

    /// The OpenSubtitles plugin's enabled flag (gl-2025). A plugin state that
    /// cannot be read leaves the provider on, as it was before the flag was
    /// read.
    async fn is_enabled(&self) -> bool {
        match self.plugins.get_plugin(PLUGIN_ID).await {
            Ok(plugin) => plugin.is_none_or(|plugin| plugin.enabled),
            Err(error) => {
                tracing::debug!(%error, "could not read the OpenSubtitles plugin's state; using it");
                true
            }
        }
    }

    async fn search(
        &self,
        request: &SubtitleSearchRequest,
    ) -> Result<Vec<RemoteSubtitleInfo>, ServiceError> {
        if self.api.upgrade_required() {
            return Ok(Vec::new());
        }
        let cfg = self.config().await?;
        if !cfg.is_configured() {
            // Unconfigured provider contributes no candidates (not an error).
            return Ok(Vec::new());
        }
        if !self.may_search(request, &cfg).await? {
            return Ok(Vec::new());
        }
        let imdb_id = imdb_number(request.imdb_id.as_deref());
        let episode = request.content_type == SubtitleMediaType::Episode;
        if episode
            && (request.index_number.is_none()
                || request.parent_index_number.is_none()
                || request.series_name.as_deref().is_none_or(str::is_empty))
        {
            tracing::debug!(item_id = %request.item_id, "episode information missing; not searched");
            return Ok(Vec::new());
        }
        let Some(media_path) = request
            .media_path
            .as_deref()
            .filter(|path| !path.is_empty())
        else {
            tracing::debug!(item_id = %request.item_id, "no media path; not searched");
            return Ok(Vec::new());
        };
        let hash = if media_path.to_ascii_lowercase().ends_with(".strm") {
            None
        } else {
            movie_hash(media_path)
                .await
                .map_err(|e| ServiceError::backend(format!("subtitle movie hash failed: {e}")))?
        };
        if request.is_perfect_match == Some(true) && hash.is_none() {
            // Only hash matches would be kept, and nothing matches without a hash.
            tracing::debug!(item_id = %request.item_id, "perfect match requested but the file has no hash; not searched");
            return Ok(Vec::new());
        }
        let Some(language) = self.search_language(request, &cfg).await? else {
            // Not searched, as upstream; at debug, since the scheduled task asks once per video.
            tracing::debug!(
                item_id = %request.item_id,
                language = ?request.language,
                "OpenSubtitles has no code for this language"
            );
            return Ok(Vec::new());
        };
        let options = search_options(request, language, hash, imdb_id, media_path);

        let items = self.search_pages(&cfg, &options).await?;
        let bad_ids = self
            .bad_subtitle_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(map_search(items, request, imdb_id, &bad_ids))
    }

    async fn validate_login(&self, config_json: &[u8]) -> Result<ProviderLogin, ServiceError> {
        let cfg: OpenSubtitlesConfig = serde_json::from_slice(config_json)
            .map_err(|_| ServiceError::invalid_input("invalid OpenSubtitles configuration"))?;
        self.validate_config(&cfg).await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "GetSubtitlesInternal's steps, in its order"
    )]
    async fn get_subtitles(
        &self,
        provider_local_id: &str,
    ) -> Result<SubtitleResponse, ServiceError> {
        // Port of `GetSubtitlesInternal`, in its order: the id, the quota,
        // the id's parts, then the account (`GetLoginAsync`).
        if provider_local_id.trim().is_empty() {
            return Err(ServiceError::invalid_input(
                "Missing param (Parameter 'id')",
            ));
        }
        if self.api.upgrade_required() {
            return Err(ServiceError::backend(UPGRADE_REQUIRED));
        }
        let cfg = self.config().await?;
        {
            let mut state = self.lock_state().await;
            self.ensure_quota(&mut state, &cfg).await?;
        }
        let parsed = parse_subtitle_id(provider_local_id)?;
        let file_id = parsed.file_id;
        if !cfg.has_account() {
            return Err(ServiceError::unauthorized(
                "Account username and/or password are not set up",
            ));
        }

        // `SendAuthenticatedAsync`: a rejected token is dropped and the
        // download tried once more with a fresh login; a second rejection
        // marks the credentials invalid.
        let mut retried = false;
        let link = loop {
            let token = {
                let mut state = self.lock_state().await;
                self.login(&mut state, &cfg)
                    .await?
                    .ok_or_else(|| ServiceError::unauthorized(NO_LOGIN))?
            };
            let (status, reason, body) = self
                .request_download(&cfg, &token, file_id, &parsed.format)
                .await?;
            // Upstream's `ApiResponse` reads no data from a failed reply, which
            // leaves its 406 branch and the reset time it carries unreachable;
            // they are read here, as the plugin means them to be.
            let info: Option<DownloadResponse> = if status.is_success() {
                // The reply that does not parse is left out of the message:
                // it may hold the one-time link (LOGGING.md §5).
                serde_json::from_slice(&body).map_err(|_| {
                    ServiceError::backend(format!(
                        "Failed to parse response, code: {}, context: file id: {file_id}",
                        status_name(status)
                    ))
                })?
            } else {
                serde_json::from_slice(&body).ok().flatten()
            };
            // The plugin's `int Remaining`: a reply without the count reads as
            // none left; a `null` reply (no data) as unknown.
            let remaining = info.as_ref().map(|info| info.remaining.unwrap_or(0));
            let mut state = self.lock_state().await;
            if status == reqwest::StatusCode::UNAUTHORIZED {
                state.forget_rejected(&token);
                if retried {
                    let body = String::from_utf8_lossy(&body);
                    self.mark_credentials_invalid(&mut state, &cfg, status, &body)
                        .await;
                    return Err(ServiceError::unauthorized(REJECTED_LOGIN));
                }
                tracing::info!(
                    file_id,
                    "OpenSubtitles rejected the login token, logging in again"
                );
                retried = true;
                continue;
            }
            if let Some(reset) = info.as_ref().and_then(|info| info.reset_time)
                && let Some(quota) = state.account_quota(&cfg)
            {
                update_reset_time(quota, reset);
            }
            if status == reqwest::StatusCode::NOT_ACCEPTABLE
                && remaining.is_some_and(|remaining| remaining <= 0)
            {
                if let Some(quota) = state.account_quota(&cfg) {
                    quota.remaining_downloads = Some(0);
                }
                return Err(download_limit_reached());
            }
            if !status.is_success() {
                return Err(invalid_download_response(
                    file_id,
                    status,
                    &body,
                    reason.as_deref(),
                ));
            }
            if let Some(quota) = state.account_quota(&cfg) {
                quota.remaining_downloads = remaining;
                // Info, as upstream: one line per subtitle a user downloads,
                // bounded by the account's daily quota.
                tracing::info!(remaining, "remaining OpenSubtitles downloads");
            }
            break info
                .and_then(|info| info.link)
                .filter(|link| !link.trim().is_empty())
                .ok_or_else(|| {
                    ServiceError::backend(format!(
                        "Failed to obtain download link for file {file_id}: {} (empty response)",
                        status_name(status)
                    ))
                })?;
        };

        let content = self
            .download_link(&link, file_id, cfg.effective_api_key())
            .await?;

        Ok(SubtitleResponse {
            language: parsed.language,
            format: parsed.format,
            is_forced: parsed.is_forced,
            is_hearing_impaired: parsed.is_hearing_impaired,
            content,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn limiter_transport_errors_preserve_the_reqwest_source() {
        use std::error::Error as _;
        let error = reqwest::Client::new()
            .get("invalid URL")
            .build()
            .unwrap_err();
        let error = super::request_err(super::RequestError::Http(error));
        let mut source = error.source();
        let mut found = false;
        while let Some(error) = source {
            found |= error.downcast_ref::<reqwest::Error>().is_some();
            source = error.source();
        }
        assert!(found);
    }

    use super::*;

    /// The vendored settings page loads its script by the name it is
    /// registered under, the script reads and saves the configuration of this
    /// plugin's id, and it is served as JavaScript: jellyfin-web imports it as
    /// a module, which a browser refuses as `text/html`.
    #[test]
    fn the_settings_page_loads_its_script_which_addresses_this_plugin() {
        let [page, script] = config_pages();
        let html = std::str::from_utf8(&page.bytes).unwrap();
        assert_eq!(page.name, "opensubtitles");
        assert!(html.contains(&format!(r#"data-controller="__plugin/{}""#, script.name)));
        let js = std::str::from_utf8(&script.bytes).unwrap();
        assert!(js.contains(&format!("pluginUniqueId: '{PLUGIN_ID}'")));
        assert_eq!(script.content_type, Some("application/javascript"));
    }

    #[tokio::test]
    async fn movie_hash_uses_file_size_and_little_endian_end_blocks() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("movie.mkv");
        let mut bytes = vec![0u8; 131_072];
        bytes[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        bytes[131_064..].copy_from_slice(&2u64.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            movie_hash(path.to_str().unwrap()).await.unwrap().as_deref(),
            Some("0000000000020001")
        );
        // Exactly 64 KiB: the two blocks overlap completely.
        bytes.truncate(65_536);
        bytes[..8].copy_from_slice(&1u64.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            movie_hash(path.to_str().unwrap()).await.unwrap().as_deref(),
            Some("0000000000010002")
        );
        std::fs::write(&path, b"short").unwrap();
        assert_eq!(movie_hash(path.to_str().unwrap()).await.unwrap(), None);
    }

    #[test]
    fn config_parses_pascal_case_and_detects_configured() {
        let cfg: OpenSubtitlesConfig =
            serde_json::from_str(r#"{"ApiKey":"k","Username":"u","Password":"p"}"#).unwrap();
        assert_eq!(cfg.api_key.expose_secret(), "k");
        assert!(cfg.is_configured());
        assert!(!OpenSubtitlesConfig::default().is_configured());
    }

    #[test]
    fn account_uses_shared_key_unless_overridden() {
        for key in ["", "  ", " custom-key "] {
            let cfg: OpenSubtitlesConfig = serde_json::from_value(serde_json::json!({
                "Username": "user", "Password": "password", "ApiKey": key
            }))
            .unwrap();
            assert!(cfg.is_configured());
            assert_eq!(
                cfg.effective_api_key(),
                if key.trim().is_empty() {
                    DEFAULT_API_KEY
                } else {
                    "custom-key"
                }
            );
        }
        let cfg: OpenSubtitlesConfig =
            serde_json::from_str(r#"{"Username":"user","Password":"password"}"#).unwrap();
        assert!(cfg.is_configured(), "Jellyfin config has no ApiKey field");
        assert_eq!(cfg.effective_api_key(), DEFAULT_API_KEY);
        for config in [
            "{}",
            r#"{"Username":"user"}"#,
            r#"{"Password":"password"}"#,
            r#"{"Username":" ","Password":"password","ApiKey":" "}"#,
        ] {
            let cfg: OpenSubtitlesConfig = serde_json::from_str(config).unwrap();
            assert!(!cfg.is_configured(), "{config}");
        }
    }

    #[tokio::test]
    async fn login_sends_shared_key_or_operator_override() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        for key in ["", " custom-key "] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let response = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = [0; 4096];
                let n = socket.read(&mut bytes).await.unwrap();
                let request = String::from_utf8_lossy(&bytes[..n]).into_owned();
                let body = r#"{"token":"test-token"}"#;
                socket.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ).as_bytes()).await.unwrap();
                request
            });
            let plugins =
                crate::plugin_config::tests_support::manager_with(PLUGIN_ID, b"{}".to_vec());
            let mut provider = OpenSubtitlesProvider::new(plugins);
            provider.base_url = base_url;
            let cfg = OpenSubtitlesConfig {
                api_key: SecretString::from(key),
                username: "user".to_owned(),
                password: SecretString::from("password"),
                credentials_invalid: false,
            };
            provider
                .validate_config(&cfg)
                .await
                .expect("account can log in");
            let request = response.await.unwrap();
            assert!(request.starts_with("POST /login "));
            let expected = if key.is_empty() {
                DEFAULT_API_KEY
            } else {
                "custom-key"
            };
            assert!(
                request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case(&format!("api-key: {expected}")))
            );
        }
    }

    /// gl-25: `ValidateLoginInfo` reports the account's allowed downloads and
    /// logs the session it opened out again (`LogOutAsync`); a refused login
    /// is never logged out.
    #[tokio::test]
    async fn validating_an_account_reports_its_downloads_and_logs_out() {
        let mock = ApiMock::start(|_| {
            vec![
                (
                    "/login",
                    vec![(
                        200,
                        format!(
                            r#"{{"token":"{}","user":{{"allowed_downloads":100}}}}"#,
                            token(FUTURE_PAYLOAD)
                        ),
                    )],
                ),
                ("/logout", vec![(200, "{}".to_owned())]),
            ]
        });
        let mock = mock.await;
        let (provider, _) = account_provider(&mock, "user");
        let login = provider
            .validate_login(br#"{"Username":"user","Password":"secret"}"#)
            .await
            .expect("valid account");
        assert_eq!(login.allowed_downloads, 100);
        assert_eq!(mock.count("POST /login"), 1);
        assert_eq!(mock.count("DELETE /logout"), 1);

        let refusing = ApiMock::start(|_| {
            vec![(
                "/login",
                vec![(
                    401,
                    r#"{"message":"Error, invalid username/password"}"#.to_owned(),
                )],
            )]
        })
        .await;
        let (provider, _) = account_provider(&refusing, "user");
        let error = provider
            .validate_login(br#"{"Username":"user","Password":"wrong"}"#)
            .await
            .expect_err("refused");
        assert!(
            matches!(&error, ServiceError::Unauthorized(m) if m == "Error, invalid username/password"),
            "{error:?}"
        );
        assert_eq!(refusing.count("DELETE /logout"), 0);
    }

    /// `ValidateLoginInfo`'s message: `"{response.Code} - {body}"` for a body
    /// under 150 characters, the bare code otherwise, and the body's own
    /// `message` when it has one, the shared key's refusal reworded.
    #[rstest::rstest]
    #[case(
        401,
        r#"{"message":"You cannot consume this service"}"#,
        "Invalid API key provided"
    )]
    #[case(
        401,
        r#"{"message":"Error, invalid username/password","status":401}"#,
        "Error, invalid username/password"
    )]
    #[case(403, "nope", "Forbidden - nope")]
    #[case(429, r#"x"message":y"#, "TooManyRequests - x\"message\":y")]
    #[case(502, &"z".repeat(150), "BadGateway")]
    #[case(426, r#"{"message":"upgrade"}"#, UPGRADE_REQUIRED)]
    fn a_rejected_login_is_explained_as_upstream_does(
        #[case] status: u16,
        #[case] body: &str,
        #[case] expected: &str,
    ) {
        let status = reqwest::StatusCode::from_u16(status).unwrap();
        assert_eq!(rejected_login_message(status, body), expected);
    }

    /// A mocked OpenSubtitles API. Each route (a path substring) answers its
    /// queued `(status, body)` replies in order and then repeats the last;
    /// every request line (`METHOD /path`) is recorded.
    struct ApiMock {
        base_url: String,
        requests: Arc<std::sync::Mutex<Vec<String>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for ApiMock {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl ApiMock {
        /// Starts the mock; `routes` gets its base URL, for download links.
        async fn start(
            routes: impl FnOnce(&str) -> Vec<(&'static str, Vec<(u16, String)>)>,
        ) -> Self {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let routes = Arc::new(std::sync::Mutex::new(
                routes(&base_url)
                    .into_iter()
                    .map(|(path, replies)| (path, std::collections::VecDeque::from(replies)))
                    .collect::<Vec<_>>(),
            ));
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = Arc::clone(&requests);
            let handle = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let routes = Arc::clone(&routes);
                    let seen = Arc::clone(&seen);
                    tokio::spawn(async move {
                        let mut buffer = vec![0u8; 16 * 1024];
                        let n = socket.read(&mut buffer).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..n]).into_owned();
                        let line = request.lines().next().unwrap_or("").to_owned();
                        let mut parts = line.split_whitespace();
                        let (method, path) = (
                            parts.next().unwrap_or("").to_owned(),
                            parts.next().unwrap_or("").to_owned(),
                        );
                        seen.lock().unwrap().push(format!("{method} {path}"));
                        let (status, body) = {
                            let mut routes = routes.lock().unwrap();
                            routes
                                .iter_mut()
                                .find(|(route, _)| path.contains(route))
                                .map_or_else(
                                    || (404, "{}".to_owned()),
                                    |(_, replies)| {
                                        if replies.len() > 1 {
                                            replies.pop_front().unwrap()
                                        } else {
                                            replies.front().cloned().unwrap()
                                        }
                                    },
                                )
                        };
                        // `with_headers`: what precedes a blank line is headers.
                        let (headers, body) = body
                            .split_once("\r\n\r\n")
                            .map_or((String::new(), body.as_str()), |(headers, body)| {
                                (format!("{headers}\r\n"), body)
                            });
                        let response = format!(
                            "HTTP/1.1 {status} Mock\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
            Self {
                base_url,
                requests,
                handle,
            }
        }

        /// How many requests started with `prefix` (`"POST /login"`).
        fn count(&self, prefix: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.starts_with(prefix))
                .count()
        }
    }

    /// A reply that also sends `headers` (CRLF-separated `Name: value` lines).
    fn with_headers(status: u16, headers: &str, body: &str) -> (u16, String) {
        (status, format!("{headers}\r\n\r\n{body}"))
    }

    /// A JWT whose payload is `{"exp": exp}` (the signature is not checked).
    fn token(payload: &str) -> String {
        format!("eyJhbGciOiJIUzI1NiJ9.{payload}.c2ln")
    }

    /// `{"exp":4102444800}`: 2100-01-01.
    const FUTURE_PAYLOAD: &str = "eyJleHAiOjQxMDI0NDQ4MDB9";
    /// `{"exp":1000000000}`: 2001-09-09.
    const PAST_PAYLOAD: &str = "eyJleHAiOjEwMDAwMDAwMDB9";

    fn login_reply(payload: &str) -> (u16, String) {
        (200, format!(r#"{{"token":"{}"}}"#, token(payload)))
    }

    fn user_reply(remaining: i32, reset: &str) -> (u16, String) {
        (
            200,
            format!(
                r#"{{"data":{{"allowed_downloads":20,"remaining_downloads":{remaining},"reset_time_utc":"{reset}"}}}}"#
            ),
        )
    }

    fn download_reply(base: &str, remaining: i32) -> (u16, String) {
        (
            200,
            format!(
                r#"{{"link":"{base}/file/1.srt","remaining":{remaining},"reset_time_utc":"2100-01-01T00:00:00Z"}}"#
            ),
        )
    }

    const SRT: &str = "1\n00:00:01,000 --> 00:00:02,000\nhi\n";

    /// A provider over `mock` with an account configured, whose download
    /// links may reach `127.0.0.1`, where the mocks serve them.
    fn account_provider(
        mock: &ApiMock,
        username: &str,
    ) -> (OpenSubtitlesProvider, Arc<dyn PluginManager>) {
        let config = format!(r#"{{"Username":"{username}","Password":"secret"}}"#);
        let plugins =
            crate::plugin_config::tests_support::manager_with(PLUGIN_ID, config.into_bytes());
        let provider = OpenSubtitlesProvider::new(Arc::clone(&plugins))
            .with_base_url(&mock.base_url)
            .with_link_destinations(PrivateAllowList::parse("127.0.0.1").0);
        (provider, plugins)
    }

    /// `GetLoginAsync`: the token is kept until 5 minutes before it expires
    /// (`DateTime.UtcNow < _renewAt`), so downloads do not log in again; the
    /// user's quota is read once, after the login.
    #[tokio::test]
    async fn downloads_reuse_one_login_until_it_expires() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![download_reply(base, 19), download_reply(base, 18)],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        for _ in 0..2 {
            let response = provider.get_subtitles("srt-en-1").await.expect("download");
            assert_eq!(response.content, SRT.as_bytes());
        }

        assert_eq!(mock.count("POST /login"), 1);
        assert_eq!(mock.count("GET /infos/user"), 1);
        assert_eq!(mock.count("POST /download"), 2);
        let exp = chrono::DateTime::from_timestamp(4_102_444_800, 0).unwrap();
        assert_eq!(
            provider
                .lock_state()
                .await
                .session
                .as_ref()
                .map(|s| s.renew_at),
            Some(exp - RENEWAL_MARGIN),
            "renewed 5 minutes before it expires"
        );
    }

    /// Past its renewal time the session logs in again.
    #[tokio::test]
    async fn a_session_due_for_renewal_logs_in_again() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                ("/download", vec![download_reply(base, 19)]),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        provider.get_subtitles("srt-en-1").await.expect("download");
        due_for_renewal(&provider).await;
        provider.get_subtitles("srt-en-1").await.expect("download");

        assert_eq!(mock.count("POST /login"), 2);
    }

    /// B7: a token whose expiry is past, absent or unreadable is used for 23
    /// hours (`_fallbackLifetime`), not logged in again for every request.
    #[rstest::rstest]
    #[case::past(token(PAST_PAYLOAD))]
    #[case::no_exp(token("e30"))]
    #[case::opaque("opaque".to_owned())]
    #[tokio::test]
    async fn a_token_without_a_future_expiry_is_used_for_23_hours(#[case] token: String) {
        let mock = ApiMock::start(move |base| {
            vec![
                ("/login", vec![(200, format!(r#"{{"token":"{token}"}}"#))]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                ("/download", vec![download_reply(base, 19)]),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let before = chrono::Utc::now();
        for _ in 0..2 {
            provider.get_subtitles("srt-en-1").await.expect("download");
        }

        assert_eq!(mock.count("POST /login"), 1);
        let renew_at = provider
            .lock_state()
            .await
            .session
            .as_ref()
            .map(|s| s.renew_at)
            .expect("logged in");
        assert!(
            renew_at >= before + FALLBACK_LIFETIME
                && renew_at <= chrono::Utc::now() + FALLBACK_LIFETIME,
            "{renew_at}"
        );
    }

    /// Moves the session's renewal time into the past, as if its time had
    /// passed.
    async fn due_for_renewal(provider: &OpenSubtitlesProvider) {
        let mut state = provider.lock_state().await;
        let session = state.session.as_mut().expect("logged in");
        session.renew_at = chrono::Utc::now() - chrono::TimeDelta::seconds(1);
    }

    /// The stored `CredentialsInvalid`.
    async fn credentials_invalid(plugins: &Arc<dyn PluginManager>) -> serde_json::Value {
        let stored = plugins.get_plugin_configuration(PLUGIN_ID).await.unwrap();
        serde_json::from_slice::<serde_json::Value>(&stored).unwrap()["CredentialsInvalid"].clone()
    }

    /// gl-1160: the link OpenSubtitles answers with is a destination a third
    /// party chose. With no `subtitle_private_http_allow`, a link at a
    /// private address (loopback here) is refused and never fetched, even
    /// while image downloads may reach loopback: the image allow-list does
    /// not apply to subtitles.
    #[tokio::test]
    async fn a_link_to_a_private_address_is_refused_unfetched() {
        crate::destination::test_support::allow_loopback_images();
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                ("/download", vec![download_reply(base, 19)]),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let plugins = crate::plugin_config::tests_support::manager_with(
            PLUGIN_ID,
            br#"{"Username":"user","Password":"secret"}"#.to_vec(),
        );
        let provider = OpenSubtitlesProvider::new(plugins).with_base_url(&mock.base_url);

        let error = provider
            .get_subtitles("srt-en-1")
            .await
            .expect_err("a private link is refused");

        assert!(
            error.to_string().contains("subtitle_private_http_allow"),
            "{error}"
        );
        assert_eq!(mock.count("POST /download"), 1);
        assert_eq!(mock.count("GET /file/"), 0, "the link was never fetched");
    }

    /// A link at an address `subtitle_private_http_allow` lists is fetched,
    /// with the `User-Agent` OpenSubtitles requires.
    #[tokio::test]
    async fn a_listed_link_is_fetched_with_the_user_agent() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let link = format!("http://{}/file/1.srt", listener.local_addr().unwrap());
        let file = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            let n = socket.read(&mut bytes).await.unwrap();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SRT}",
                        SRT.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            String::from_utf8_lossy(&bytes[..n]).to_ascii_lowercase()
        });
        let mock = ApiMock::start(move |_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![(200, format!(r#"{{"link":"{link}","remaining":19}}"#))],
                ),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let response = provider.get_subtitles("srt-en-1").await.expect("download");

        assert_eq!(response.content, SRT.as_bytes());
        let request = file.await.unwrap();
        assert!(
            request.contains(&format!("user-agent: {}", USER_AGENT.to_ascii_lowercase())),
            "{request}"
        );
    }

    /// `DownloadSubtitleAsync` sends the link through `RequestHandler`, which
    /// adds the `Api-Key` that `POST /download` sent (the operator's override,
    /// else the shared key), and `HttpClient` keeps it on every redirect hop
    /// (gl-2132).
    #[rstest::rstest]
    #[case::shared_key("", DEFAULT_API_KEY)]
    #[case::override_key("operator-key", "operator-key")]
    #[tokio::test]
    async fn the_link_and_each_redirect_hop_carry_the_api_key(
        #[case] api_key: &str,
        #[case] sent: &str,
    ) {
        use crate::mock_http::MockServer;
        let file = MockServer::start_raw(vec![MockServer::raw_ok("", SRT.as_bytes())]).await;
        let hop = format!(
            "HTTP/1.1 302 Found\r\nLocation: {}/file/1.srt\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n",
            file.base_url
        );
        let source = MockServer::start_raw(vec![hop.into_bytes()]).await;
        let link = format!("{}/link/1.srt", source.base_url);
        let mock = ApiMock::start(move |_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![(200, format!(r#"{{"link":"{link}","remaining":19}}"#))],
                ),
            ]
        })
        .await;
        let config = format!(r#"{{"ApiKey":"{api_key}","Username":"user","Password":"secret"}}"#);
        let plugins =
            crate::plugin_config::tests_support::manager_with(PLUGIN_ID, config.into_bytes());
        let provider = OpenSubtitlesProvider::new(plugins)
            .with_base_url(&mock.base_url)
            .with_link_destinations(PrivateAllowList::parse("127.0.0.1").0);

        let response = provider.get_subtitles("srt-en-1").await.expect("download");

        assert_eq!(response.content, SRT.as_bytes());
        let header = format!("api-key: {}\r\n", sent.to_ascii_lowercase());
        for (server, what) in [(&source, "the link"), (&file, "the redirect hop")] {
            let heads = server.heads();
            assert_eq!(heads.len(), 1, "{what} was fetched once");
            assert!(heads[0].contains(&header), "{what}: {}", heads[0]);
        }
    }

    /// A link on a listed host that redirects to a private address the list
    /// does not name is refused at the hop, and nothing reaches that address.
    #[tokio::test]
    async fn a_redirect_from_a_listed_link_to_a_private_address_is_refused() {
        use crate::mock_http::MockServer;
        let secret = MockServer::start_raw(vec![MockServer::raw_ok("", SRT.as_bytes())]).await;
        let secret_port = secret.base_url.rsplit(':').next().unwrap().to_owned();
        let hop = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{secret_port}/secret\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let source = MockServer::start_raw(vec![hop.into_bytes()]).await;
        let source_port = source.base_url.rsplit(':').next().unwrap().to_owned();
        let mock = ApiMock::start(move |_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![(
                        200,
                        format!(
                            r#"{{"link":"http://localhost:{source_port}/file/1.srt","remaining":19}}"#
                        ),
                    )],
                ),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");
        let provider = provider.with_link_destinations(PrivateAllowList::parse("localhost").0);

        let error = provider
            .get_subtitles("srt-en-1")
            .await
            .expect_err("the hop is refused");

        assert!(
            error.to_string().contains("subtitle_private_http_allow"),
            "{error}"
        );
        assert_eq!(source.requests(), 1, "the listed link was fetched");
        assert_eq!(secret.requests(), 0, "the hop was never sent");
    }

    /// A link that answers an error status fails the download without naming
    /// the link: it is a one-time capability URL, and the error reaches the
    /// server log (gl-178).
    #[tokio::test]
    async fn a_failed_link_fetch_keeps_the_link_out_of_the_error() {
        use crate::mock_http::MockServer;
        let source = MockServer::start_raw(vec![MockServer::raw_status("404 Not Found")]).await;
        let source_port = source.base_url.rsplit(':').next().unwrap().to_owned();
        let mock = ApiMock::start(move |_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![(
                        200,
                        format!(
                            r#"{{"link":"http://localhost:{source_port}/file/one-time-token.srt","remaining":19}}"#
                        ),
                    )],
                ),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");
        let provider = provider.with_link_destinations(PrivateAllowList::parse("localhost").0);

        let error = provider
            .get_subtitles("srt-en-1")
            .await
            .expect_err("a 404 link fails the download");

        assert_eq!(
            error.message(),
            "Subtitle with Id 1 could not be downloaded: NotFound"
        );
        let text = format!("{error} {error:?}");
        assert!(!text.contains("one-time-token"), "{text}");
        assert_eq!(source.requests(), 1, "the link was fetched");
    }

    /// `HttpStatusCode.Unauthorized` on `/download`: the token is dropped and
    /// the download tried again with a fresh login.
    #[tokio::test]
    async fn a_rejected_token_logs_in_again_and_retries() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![
                        (401, r#"{"message":"expired"}"#.to_owned()),
                        download_reply(base, 19),
                    ],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        provider.get_subtitles("srt-en-1").await.expect("download");

        assert_eq!(mock.count("POST /login"), 2);
        assert_eq!(mock.count("POST /download"), 2);
    }

    /// `NotAcceptable` with no downloads left: the quota is spent, and until
    /// its reset time no download is attempted at all.
    #[tokio::test]
    async fn a_spent_quota_stops_downloads_until_it_resets() {
        let mock = ApiMock::start(|_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(1, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![(
                        406,
                        r#"{"remaining":0,"reset_time_utc":"2100-01-01T00:00:00Z","message":"limit"}"#
                            .to_owned(),
                    )],
                ),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        for _ in 0..2 {
            let error = provider.get_subtitles("srt-en-1").await.expect_err("limit");
            assert!(
                error.to_string().contains("download limit reached"),
                "{error}"
            );
            // The plugin's RateLimitExceededException, which callers tell apart.
            assert!(
                ferrofin_traits::subtitles::is_rate_limit_exceeded(&error),
                "{error:?}"
            );
        }

        // The quota is checked before the id is.
        let error = provider.get_subtitles("srt-en").await.expect_err("limit");
        assert!(
            ferrofin_traits::subtitles::is_rate_limit_exceeded(&error),
            "{error:?}"
        );
        assert_eq!(
            mock.count("POST /download"),
            1,
            "the second try never asked"
        );
    }

    /// Past the quota's reset time, the user's quota is read again
    /// (`UpdateUserInfo`) and downloads resume.
    #[tokio::test]
    async fn a_passed_reset_time_reads_the_quota_again() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(5, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![
                        (
                            406,
                            r#"{"remaining":0,"reset_time_utc":"2001-01-01T00:00:00Z"}"#.to_owned(),
                        ),
                        download_reply(base, 4),
                    ],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let error = provider.get_subtitles("srt-en-1").await.expect_err("spent");
        assert!(
            error.to_string().contains("download limit reached"),
            "{error}"
        );
        provider
            .get_subtitles("srt-en-1")
            .await
            .expect("the reset passed: downloads resume");

        assert_eq!(mock.count("GET /infos/user"), 2);
        assert_eq!(mock.count("POST /download"), 2);
        assert_eq!(mock.count("POST /login"), 1);
    }

    /// Past the reset time, a spent session whose token has expired is not
    /// read again with that token: the download logs in afresh, which reads
    /// the quota.
    #[tokio::test]
    async fn an_expired_spent_session_logs_in_again_past_its_reset() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                (
                    "/infos/user",
                    vec![
                        user_reply(0, "2001-01-01T00:00:00Z"),
                        user_reply(5, "2100-01-01T00:00:00Z"),
                    ],
                ),
                (
                    "/download",
                    vec![
                        (
                            406,
                            r#"{"remaining":0,"reset_time_utc":"2001-01-01T00:00:00Z"}"#.to_owned(),
                        ),
                        download_reply(base, 4),
                    ],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        provider.get_subtitles("srt-en-1").await.expect_err("spent");
        due_for_renewal(&provider).await;
        provider
            .get_subtitles("srt-en-1")
            .await
            .expect("a fresh login");

        assert_eq!(mock.count("POST /login"), 2);
        assert_eq!(
            mock.count("GET /infos/user"),
            2,
            "no read with the expired token"
        );
    }

    /// Past the reset time, a refused quota read drops the session instead of
    /// leaving the quota spent for good.
    #[tokio::test]
    async fn a_refused_quota_read_past_the_reset_logs_in_again() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                (
                    "/infos/user",
                    vec![
                        user_reply(0, "2001-01-01T00:00:00Z"),
                        (401, r#"{"message":"revoked"}"#.to_owned()),
                        user_reply(5, "2100-01-01T00:00:00Z"),
                    ],
                ),
                (
                    "/download",
                    vec![
                        (
                            406,
                            r#"{"remaining":0,"reset_time_utc":"2001-01-01T00:00:00Z"}"#.to_owned(),
                        ),
                        download_reply(base, 4),
                    ],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        provider.get_subtitles("srt-en-1").await.expect_err("spent");
        provider
            .get_subtitles("srt-en-1")
            .await
            .expect("a fresh login");

        assert_eq!(mock.count("POST /login"), 2);
        assert_eq!(mock.count("GET /infos/user"), 3);
    }

    /// B7, `SendAuthenticatedAsync`: the retry after a rejected token is
    /// bounded. A second rejection marks the credentials invalid (saved in the
    /// plugin's settings) and fails the download with upstream's message; the
    /// next download fails at once ("Unable to login"), with no login tried,
    /// until the settings are saved again.
    #[tokio::test]
    async fn a_second_rejection_marks_the_credentials_invalid() {
        let mock = ApiMock::start(|_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                ("/download", vec![(401, r#"{"message":"no"}"#.to_owned())]),
            ]
        })
        .await;
        let (provider, plugins) = account_provider(&mock, "user");

        let error = provider.get_subtitles("srt-en-1").await.expect_err("401");
        assert!(matches!(error, ServiceError::Unauthorized(_)), "{error:?}");
        assert_eq!(error.message(), REJECTED_LOGIN);
        assert_eq!(mock.count("POST /login"), 2);
        assert_eq!(mock.count("POST /download"), 2);
        assert_eq!(credentials_invalid(&plugins).await, true);
        assert!(provider.lock_state().await.session.is_none());

        let error = provider
            .get_subtitles("srt-en-1")
            .await
            .expect_err("invalid");
        assert!(matches!(error, ServiceError::Unauthorized(_)), "{error:?}");
        assert_eq!(error.message(), NO_LOGIN);
        assert_eq!(
            mock.count("POST /login"),
            2,
            "no login with invalid credentials"
        );
        assert_eq!(mock.count("POST /download"), 2);

        // A save of the settings (the settings page clears the flag) logs in
        // again.
        plugins
            .set_plugin_configuration(
                PLUGIN_ID,
                br#"{"Username":"user","Password":"secret"}"#.to_vec(),
            )
            .await
            .unwrap();
        provider.configuration_changed();
        provider.get_subtitles("srt-en-1").await.expect_err("401");
        assert_eq!(mock.count("POST /login"), 4);
    }

    /// The flag is saved only into settings that still name the refused
    /// account: a save for another account since is left as it is.
    #[tokio::test]
    async fn invalid_credentials_are_not_saved_over_another_account() {
        let mock = ApiMock::start(|_| vec![("/login", vec![(401, "{}".to_owned())])]).await;
        let (provider, plugins) = account_provider(&mock, "user");
        let refused: OpenSubtitlesConfig =
            serde_json::from_str(r#"{"Username":"user","Password":"secret"}"#).unwrap();
        plugins
            .set_plugin_configuration(
                PLUGIN_ID,
                br#"{"Username":"other","Password":"secret"}"#.to_vec(),
            )
            .await
            .unwrap();

        let mut state = provider.lock_state().await;
        provider
            .mark_credentials_invalid(
                &mut state,
                &refused,
                reqwest::StatusCode::UNAUTHORIZED,
                "{}",
            )
            .await;

        assert_eq!(credentials_invalid(&plugins).await, serde_json::Value::Null);
    }

    /// A login check that works clears `CredentialsInvalid` while the settings
    /// name the account it checked, and leaves another account's mark.
    #[tokio::test]
    async fn a_working_login_check_clears_the_mark_of_its_account() {
        let mock = ApiMock::start(|_| vec![("/login", vec![login_reply(FUTURE_PAYLOAD)])]).await;
        let (provider, plugins) = account_provider(&mock, "user");
        plugins
            .set_plugin_configuration(
                PLUGIN_ID,
                br#"{"Username":"user","Password":"secret","CredentialsInvalid":true}"#.to_vec(),
            )
            .await
            .unwrap();

        provider
            .validate_login(br#"{"Username":"other","Password":"secret"}"#)
            .await
            .expect("validated");
        assert_eq!(credentials_invalid(&plugins).await, true);
        provider
            .validate_login(br#"{"Username":"user","Password":"secret"}"#)
            .await
            .expect("validated");
        assert_eq!(credentials_invalid(&plugins).await, false);
    }

    /// `Login`'s account check: a download without a username or password
    /// fails before any request.
    #[tokio::test]
    async fn downloads_need_an_account() {
        let mock = ApiMock::start(|_| Vec::new()).await;
        let (provider, _) = account_provider(&mock, " ");

        let error = provider
            .get_subtitles("srt-en-1")
            .await
            .expect_err("no account");

        assert!(matches!(error, ServiceError::Unauthorized(_)), "{error:?}");
        assert_eq!(
            error.message(),
            "Account username and/or password are not set up"
        );
        assert_eq!(mock.count(""), 0);
    }

    /// `GetSubtitlesInternal` checks the id before the account: a blank id is
    /// its `ArgumentException` (a 400), a malformed one its `FormatException`
    /// (a 500), neither asking anything of the API.
    #[tokio::test]
    async fn the_id_is_checked_before_the_account() {
        let mock = ApiMock::start(|_| Vec::new()).await;
        let (provider, _) = account_provider(&mock, " ");

        let error = provider.get_subtitles(" ").await.expect_err("blank id");
        assert!(matches!(error, ServiceError::InvalidInput(_)), "{error:?}");
        assert_eq!(error.message(), "Missing param (Parameter 'id')");
        let error = provider
            .get_subtitles("srt-en")
            .await
            .expect_err("malformed");
        assert!(matches!(error, ServiceError::Backend(_)), "{error:?}");
        assert_eq!(error.message(), "Invalid subtitle id format: srt-en");
        assert_eq!(mock.count(""), 0);
    }

    /// A refused download names the API's reply, except an HTML page.
    #[tokio::test]
    async fn a_refused_download_names_the_reply_unless_it_is_html() {
        let mock = ApiMock::start(|_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![
                        (403, r#"{"message":"forbidden"}"#.to_owned()),
                        (503, "<HTML><body>down</body></HTML>".to_owned()),
                    ],
                ),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let error = provider.get_subtitles("srt-en-1").await.expect_err("403");
        assert_eq!(
            error.message(),
            "Invalid response for file 1: Forbidden\n\n{\"message\":\"forbidden\"}"
        );
        let error = provider.get_subtitles("srt-en-1").await.expect_err("503");
        assert_eq!(
            error.message(),
            "Invalid response for file 1: ServiceUnavailable\n\n[html]"
        );
    }

    /// The quota only informs downloads: a reply missing its reset time, or
    /// carrying an unreadable one, does not fail a download.
    #[tokio::test]
    async fn a_partial_quota_does_not_fail_a_download() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![(200, r#"{"data":{"remaining_downloads":20}}"#.to_owned())]),
                (
                    "/download",
                    vec![(
                        200,
                        format!(r#"{{"link":"{base}/file/1.srt","remaining":19,"reset_time_utc":"soon"}}"#),
                    )],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let response = provider.get_subtitles("srt-en-1").await.expect("download");

        assert_eq!(response.content, SRT.as_bytes());
    }

    /// A `/download` reply that does not parse fails as the plugin's
    /// `ApiResponse` does, without the reply, which may hold the link; a
    /// `null` reply is one with no link.
    #[tokio::test]
    async fn an_unreadable_download_reply_fails_without_its_body() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![
                        (200, format!(r#"{{"link":"{base}/file/1.srt","remaining":"#)),
                        (200, "null".to_owned()),
                    ],
                ),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let error = provider
            .get_subtitles("srt-en-1")
            .await
            .expect_err("bad reply");
        assert_eq!(
            error.message(),
            "Failed to parse response, code: OK, context: file id: 1"
        );
        let error = provider
            .get_subtitles("srt-en-1")
            .await
            .expect_err("no data");
        assert_eq!(
            error.message(),
            "Failed to obtain download link for file 1: OK (empty response)"
        );
        assert_eq!(mock.count("GET /file/"), 0);
    }

    /// The plugin's `int Remaining`: a download reply without the count
    /// leaves none, so the next download waits for the reset time.
    #[tokio::test]
    async fn a_download_reply_without_its_count_spends_the_quota() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![(
                        200,
                        format!(
                            r#"{{"link":"{base}/file/1.srt","reset_time_utc":"2100-01-01T00:00:00Z"}}"#
                        ),
                    )],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        provider.get_subtitles("srt-en-1").await.expect("download");
        let error = provider.get_subtitles("srt-en-1").await.expect_err("spent");

        assert!(
            ferrofin_traits::subtitles::is_rate_limit_exceeded(&error),
            "{error:?}"
        );
        assert_eq!(mock.count("POST /download"), 1);
    }

    /// `LoginInfo.User` is the login reply's account until the quota read
    /// replaces it, so with that read refused a download still counts the
    /// quota down, and a spent one stops the next download.
    #[tokio::test]
    async fn a_refused_quota_read_still_counts_downloads() {
        let mock = ApiMock::start(|base| {
            vec![
                (
                    "/login",
                    vec![(
                        200,
                        format!(
                            r#"{{"token":"{}","user":{{"allowed_downloads":20}}}}"#,
                            token(FUTURE_PAYLOAD)
                        ),
                    )],
                ),
                ("/infos/user", vec![(403, "{}".to_owned())]),
                (
                    "/download",
                    vec![(
                        200,
                        format!(
                            r#"{{"link":"{base}/file/1.srt","remaining":0,"reset_time_utc":"2100-01-01T00:00:00Z"}}"#
                        ),
                    )],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        provider.get_subtitles("srt-en-1").await.expect("download");
        let error = provider.get_subtitles("srt-en-1").await.expect_err("spent");

        assert!(
            ferrofin_traits::subtitles::is_rate_limit_exceeded(&error),
            "{error:?}"
        );
        assert_eq!(mock.count("POST /download"), 1);
    }

    /// The link's subtitle is handed on as UTF-8, as the plugin's
    /// `ReadAsStringAsync` and `Encoding.UTF8.GetBytes` leave it: decoded in
    /// the charset its `Content-Type` names, its byte-order mark dropped.
    #[tokio::test]
    async fn a_downloaded_subtitle_is_handed_on_as_utf8() {
        use crate::mock_http::MockServer;
        let source = MockServer::start_raw(vec![
            MockServer::raw_ok(
                "Content-Type: application/x-subrip; charset=windows-1252\r\nContent-Length: 4\r\n",
                b"caf\xE9",
            ),
            MockServer::raw_ok("Content-Length: 5\r\n", b"\xEF\xBB\xBFhi"),
        ])
        .await;
        let source_port = source.base_url.rsplit(':').next().unwrap().to_owned();
        let mock = ApiMock::start(move |_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![(
                        200,
                        format!(
                            r#"{{"link":"http://localhost:{source_port}/file/1.srt","remaining":19}}"#
                        ),
                    )],
                ),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");
        let provider = provider.with_link_destinations(PrivateAllowList::parse("localhost").0);

        let legacy = provider.get_subtitles("srt-en-1").await.expect("download");
        assert_eq!(legacy.content, "caf\u{e9}".as_bytes());
        let marked = provider.get_subtitles("srt-en-1").await.expect("download");
        assert_eq!(marked.content, b"hi");
    }

    /// `UpdateResetTime`: a reset time within two seconds of the known one is
    /// the same time.
    #[test]
    fn reset_times_within_two_seconds_are_the_same() {
        let known = chrono::DateTime::from_timestamp(4_102_444_800, 0).unwrap();
        let mut quota = UserQuota {
            reset_time: Some(known),
            ..UserQuota::default()
        };

        update_reset_time(&mut quota, known + chrono::Duration::milliseconds(1_999));
        assert_eq!(quota.reset_time, Some(known));
        update_reset_time(&mut quota, known - chrono::Duration::milliseconds(2_500));
        assert_eq!(
            quota.reset_time,
            Some(known - chrono::Duration::milliseconds(2_500))
        );
    }

    /// Downloads running at once share one login: the second waits for the
    /// first's login instead of making its own.
    #[tokio::test]
    async fn concurrent_downloads_share_one_login() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                ("/download", vec![download_reply(base, 19)]),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let (first, second) = tokio::join!(
            provider.get_subtitles("srt-en-1"),
            provider.get_subtitles("srt-en-2")
        );
        first.expect("first download");
        second.expect("second download");

        assert_eq!(mock.count("POST /login"), 1);
        assert_eq!(mock.count("GET /infos/user"), 1);
        assert_eq!(mock.count("POST /download"), 2);
    }

    /// A download that used up the quota is the last one: the next is
    /// refused until the reset time without asking the API.
    #[tokio::test]
    async fn a_download_that_spends_the_quota_is_the_last() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(1, "2100-01-01T00:00:00Z")]),
                ("/download", vec![download_reply(base, 0)]),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        provider
            .get_subtitles("srt-en-1")
            .await
            .expect("the last download");
        let error = provider.get_subtitles("srt-en-1").await.expect_err("spent");

        assert!(
            error.to_string().contains("download limit reached"),
            "{error}"
        );
        assert_eq!(mock.count("POST /download"), 1);
    }

    /// A refused token is forgotten only while the session still holds it: a
    /// session another download has already renewed is kept.
    #[test]
    fn only_the_rejected_token_is_forgotten() {
        let session = |token: &str| Session {
            username: "user".to_owned(),
            password: SecretString::from("secret".to_owned()),
            api_key: SecretString::from(DEFAULT_API_KEY.to_owned()),
            token: SecretString::from(token.to_owned()),
            renew_at: chrono::DateTime::from_timestamp(4_102_444_800, 0).unwrap(),
            quota: None,
        };
        let rejected = SecretString::from("first".to_owned());
        let mut state = DownloadState {
            session: Some(session("second")),
            ..DownloadState::default()
        };

        state.forget_rejected(&rejected);
        assert!(
            state
                .session
                .as_ref()
                .is_some_and(|s| s.holds(&SecretString::from("second".to_owned()))),
            "a session renewed by another download is kept"
        );

        state.session = Some(session("first"));
        state.forget_rejected(&rejected);
        assert!(
            state.session.is_none(),
            "the session holding the rejected token is dropped"
        );
    }

    /// `ConfigurationChanged` forces a login: a token belongs to the account
    /// it was issued for.
    #[tokio::test]
    async fn changed_credentials_log_in_again() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                ("/download", vec![download_reply(base, 19)]),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, plugins) = account_provider(&mock, "first");
        provider.get_subtitles("srt-en-1").await.expect("download");

        plugins
            .set_plugin_configuration(
                PLUGIN_ID,
                br#"{"Username":"second","Password":"secret"}"#.to_vec(),
            )
            .await
            .unwrap();
        provider.get_subtitles("srt-en-1").await.expect("download");

        assert_eq!(mock.count("POST /login"), 2);
    }

    /// `ConfigurationChanged` → `Reset`: any save of the settings, the same
    /// account's included, drops the session and the login backoff.
    #[tokio::test]
    async fn a_settings_save_drops_the_session_and_the_backoff() {
        let mock = ApiMock::start(|base| {
            vec![
                (
                    "/login",
                    vec![
                        login_reply(FUTURE_PAYLOAD),
                        (500, "{}".to_owned()),
                        login_reply(FUTURE_PAYLOAD),
                    ],
                ),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                ("/download", vec![download_reply(base, 19)]),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");
        provider.get_subtitles("srt-en-1").await.expect("download");

        provider.configuration_changed();
        let error = provider.get_subtitles("srt-en-1").await.expect_err("500");
        assert_eq!(error.message(), NO_LOGIN);
        assert_eq!(
            mock.count("POST /login"),
            2,
            "the same account logs in again"
        );
        provider
            .get_subtitles("srt-en-1")
            .await
            .expect_err("backing off");
        assert_eq!(mock.count("POST /login"), 2, "backing off");

        provider.configuration_changed();
        provider.get_subtitles("srt-en-1").await.expect("download");
        assert_eq!(mock.count("POST /login"), 3, "the backoff was dropped");
    }

    /// `LoginInfo.ExpirationDate`: the JWT payload's `exp`, in seconds; a
    /// token without one counts as expired. The last four cases are
    /// `LoginInfoTests` (`262958c`).
    #[rstest::rstest]
    #[case::year_2100(token(FUTURE_PAYLOAD), 4_102_444_800)]
    #[case::year_2001(token(PAST_PAYLOAD), 1_000_000_000)]
    #[case::no_exp(token("e30"), 0)]
    #[case::not_a_jwt("opaque".to_owned(), 0)]
    #[case::bad_base64(token("!!!"), 0)]
    #[case::empty(String::new(), 0)]
    #[case::not_a_jwt_upstream("not-a-jwt".to_owned(), 0)]
    #[case::invalid_base64("a.!!!.c".to_owned(), 0)]
    #[case::base64url(UPSTREAM_JWT.to_owned(), 1_767_268_800)]
    fn the_token_expires_at_its_exp(#[case] token: String, #[case] expected: i64) {
        assert_eq!(token_expiry(&token).timestamp(), expected);
    }

    /// `LoginInfoTests.ExpirationDate_ReadFromJwt`'s token: header
    /// `{"alg":"HS256"}`, payload `{"sub":">>>???","exp":1767268800}`, whose
    /// base64url uses `-` and `_`.
    const UPSTREAM_JWT: &str =
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI-Pj4_Pz8iLCJleHAiOjE3NjcyNjg4MDB9.sig";

    #[test]
    fn the_upstream_jwt_payload_uses_the_base64url_alphabet() {
        let payload = UPSTREAM_JWT.split('.').nth(1).unwrap();
        assert!(payload.contains(['-', '_']));
    }

    /// `_renewAt`: 5 minutes before the expiry, unless that is not more than
    /// 5 minutes away; then 23 hours on.
    #[rstest::rstest]
    #[case::a_day(24 * 60 * 60, 24 * 60 * 60 - 300)]
    #[case::just_over_ten_minutes(601, 301)]
    #[case::ten_minutes(600, 23 * 60 * 60)]
    #[case::four_minutes(240, 23 * 60 * 60)]
    #[case::past(-60, 23 * 60 * 60)]
    fn a_token_is_renewed_5_minutes_before_it_expires(
        #[case] expires_in: i64,
        #[case] renewed_in: i64,
    ) {
        let now = chrono::DateTime::from_timestamp(1_767_268_800, 0).unwrap();
        let expiry = now + chrono::TimeDelta::seconds(expires_in);
        assert_eq!(
            renew_at(expiry, now),
            now + chrono::TimeDelta::seconds(renewed_in)
        );
        assert_eq!(
            renew_at(chrono::DateTime::<chrono::Utc>::MIN_UTC, now),
            now + FALLBACK_LIFETIME
        );
    }

    /// `OnLoginFailed`'s backoff: 1, 2, 4 … minutes, at most an hour.
    #[rstest::rstest]
    #[case(1, 1)]
    #[case(2, 2)]
    #[case(3, 4)]
    #[case(6, 32)]
    #[case(7, 60)]
    #[case(11, 60)]
    #[case(u32::MAX, 60)]
    fn a_failed_login_backs_off_doubling_to_an_hour(#[case] failures: u32, #[case] minutes: i64) {
        assert_eq!(login_backoff(failures), chrono::TimeDelta::minutes(minutes));
    }

    #[test]
    fn base64url_decodes_with_and_without_padding() {
        assert_eq!(decode_base64url("aGk").as_deref(), Some(&b"hi"[..]));
        assert_eq!(decode_base64url("aGk=").as_deref(), Some(&b"hi"[..]));
        assert_eq!(decode_base64url("_-8").as_deref(), Some(&[0xff, 0xef][..]));
        assert_eq!(decode_base64url("a"), None);
    }

    #[test]
    fn candidate_language_is_the_requested_code_not_the_api_tag() {
        // The API tags pt-BR/zh-CN carry a '-'; the plugin stamps request.Language instead.
        let json = r#"{"data": [{"attributes": {"language": "pt-BR",
            "feature_details": {"feature_type": "Movie"}, "files": [{"file_id": 5}]}}]}"#;
        let parsed: SearchResponse = serde_json::from_str(json).unwrap();
        let request = SubtitleSearchRequest {
            language: "por".to_owned(),
            ..Default::default()
        };
        let c = &map_search(parsed.data, &request, 0, &HashSet::new())[0];
        assert_eq!(c.id.as_deref(), Some("srt-por-5"));
        assert_eq!(c.three_letter_iso_language_name.as_deref(), Some("por"));
        let p = parse_subtitle_id("srt-por-5").unwrap();
        assert_eq!((p.language.as_str(), p.file_id), ("por", 5));
    }

    #[test]
    fn subtitle_id_round_trips_like_the_plugin() {
        let attrs = SearchAttributes {
            hearing_impaired: Some(true),
            foreign_parts_only: Some(true),
            ..Default::default()
        };
        let id = build_subtitle_id("eng", &attrs, 42);
        assert_eq!(id, "srt-eng-42-sdh-forced");
        let p = parse_subtitle_id(&id).unwrap();
        assert_eq!(
            (p.format.as_str(), p.language.as_str(), p.file_id),
            ("srt", "eng", 42)
        );
        assert!(p.is_hearing_impaired && p.is_forced);
        let plain = parse_subtitle_id("srt-fre-7").unwrap();
        assert!(!plain.is_hearing_impaired && !plain.is_forced);
        assert_eq!(parse_subtitle_id("srt-eng-\t7\n").unwrap().file_id, 7);
    }

    /// `GetSubtitlesInternal`'s id checks fail as the C# does: its
    /// `FormatException` for fewer than three parts, and `int.Parse`'s
    /// exceptions for the file id. All are 500s upstream.
    #[rstest::rstest]
    #[case("998877", "Invalid subtitle id format: 998877")]
    #[case("srt-eng", "Invalid subtitle id format: srt-eng")]
    #[case("srt-eng-x", "The input string 'x' was not in a correct format.")]
    #[case("srt-eng--sdh", "The input string '' was not in a correct format.")]
    #[case(
        "srt-eng-2147483648",
        "Value was either too large or too small for an Int32."
    )]
    #[case(
        "srt-eng-99999999999x",
        "The input string '99999999999x' was not in a correct format."
    )]
    fn a_malformed_subtitle_id_fails_as_the_plugin_does(#[case] id: &str, #[case] expected: &str) {
        let error = parse_subtitle_id(id).err().expect("malformed");
        assert!(matches!(error, ServiceError::Backend(_)), "{error:?}");
        assert_eq!(error.message(), expected);
    }

    /// C#'s `HttpStatusCode` names, which the plugin's messages show.
    #[rstest::rstest]
    #[case(200, "OK")]
    #[case(204, "NoContent")]
    #[case(406, "NotAcceptable")]
    #[case(413, "RequestEntityTooLarge")]
    #[case(414, "RequestUriTooLong")]
    #[case(416, "RequestedRangeNotSatisfiable")]
    #[case(418, "418")]
    #[case(429, "TooManyRequests")]
    #[case(505, "HttpVersionNotSupported")]
    #[case(520, "520")]
    fn status_names_are_the_dotnet_enum_names(#[case] code: u16, #[case] expected: &str) {
        let status = reqwest::StatusCode::from_u16(code).unwrap();
        assert_eq!(status_name(status), expected);
    }

    /// `ReadAsStringAsync`: the charset, else a byte-order mark, else UTF-8,
    /// each byte-order mark dropped; bytes invalid there are kept as sent.
    #[rstest::rstest]
    #[case(b"hi".as_slice(), None, Some("hi"))]
    #[case(b"\xEF\xBB\xBFhi".as_slice(), None, Some("hi"))]
    #[case(b"\xFF\xFEh\0i\0".as_slice(), Some("text/plain"), Some("hi"))]
    #[case(b"\xFE\xFF\0h\0i".as_slice(), None, Some("hi"))]
    #[case(b"caf\xE9".as_slice(), Some("text/plain; charset=windows-1252"), Some("caf\u{e9}"))]
    #[case(b"caf\xE9".as_slice(), Some("text/plain; Charset=\"ISO-8859-1\""), Some("caf\u{e9}"))]
    #[case(b"\xEF\xBB\xBFhi".as_slice(), Some("application/x-subrip; charset=utf-8"), Some("hi"))]
    // A charset keeps another encoding's byte-order mark, as .NET does.
    #[case(b"\xEF\xBB\xBFhi".as_slice(), Some("text/plain; charset=windows-1252"), Some("\u{ef}\u{bb}\u{bf}hi"))]
    // A file that is only a byte-order mark is empty, so the download fails.
    #[case(b"\xEF\xBB\xBF".as_slice(), None, Some(""))]
    #[case(b"caf\xE9".as_slice(), None, None)]
    #[case(b"caf\xE9".as_slice(), Some("text/plain; charset=utf-8"), None)]
    fn subtitles_are_read_as_dotnet_reads_them(
        #[case] body: &[u8],
        #[case] content_type: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            read_as_string(body, content_type).unwrap().as_deref(),
            expected
        );
    }

    /// A charset no encoding answers to fails the read, as .NET's does.
    #[test]
    fn an_unknown_charset_fails_the_read() {
        let error = read_as_string(b"hi", Some("text/plain; charset=klingon")).unwrap_err();
        assert!(
            error
                .message()
                .starts_with("The character set provided in ContentType is invalid."),
            "{error:?}"
        );
    }

    /// A blank refusal names the `x-reason` header instead (`ApiResponse`).
    #[test]
    fn a_blank_refusal_names_its_reason() {
        let forbidden = reqwest::StatusCode::FORBIDDEN;
        let error = invalid_download_response(3, forbidden, b" ", Some("quota rule"));
        assert_eq!(
            error.message(),
            "Invalid response for file 3: Forbidden\n\nquota rule"
        );
        let error = invalid_download_response(3, forbidden, b"{}", Some("quota rule"));
        assert_eq!(
            error.message(),
            "Invalid response for file 3: Forbidden\n\n{}"
        );
    }

    use serde_json::json;

    /// The API's `/infos/languages` reply, listing `codes`.
    fn languages_reply(codes: &[&str]) -> (u16, String) {
        let data: Vec<_> = codes
            .iter()
            .map(|code| json!({ "language_code": code }))
            .collect();
        (200, json!({ "data": data }).to_string())
    }

    /// One `/subtitles` page of `total_pages`, holding `items` (each one
    /// result's attributes).
    fn search_page(page: i32, total_pages: i32, items: &[serde_json::Value]) -> (u16, String) {
        let data: Vec<_> = items
            .iter()
            .map(|attributes| json!({ "attributes": attributes }))
            .collect();
        let body = json!({ "total_pages": total_pages, "page": page, "data": data });
        (200, body.to_string())
    }

    /// A `/subtitles` reply with no results.
    fn no_results() -> Vec<(u16, String)> {
        vec![(200, r#"{"data":[]}"#.to_owned())]
    }

    /// One search result's attributes: `attributes` with one file, `file_id`.
    fn result(file_id: i64, mut attributes: serde_json::Value) -> serde_json::Value {
        attributes["files"] = json!([{ "file_id": file_id }]);
        attributes
    }

    /// A result for a movie, with no IMDb id.
    fn movie_result(file_id: i64) -> serde_json::Value {
        result(
            file_id,
            json!({ "feature_details": { "feature_type": "Movie" } }),
        )
    }

    /// An API whose account logs in with `remaining` downloads left, which
    /// lists `languages` and answers searches with `pages`, in order.
    async fn search_api(remaining: i32, languages: &[&str], pages: Vec<(u16, String)>) -> ApiMock {
        let languages = languages_reply(languages);
        ApiMock::start(move |_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                (
                    "/infos/user",
                    vec![user_reply(remaining, "2100-01-01T00:00:00Z")],
                ),
                ("/infos/languages", vec![languages]),
                ("/subtitles", pages),
            ]
        })
        .await
    }

    /// A manual movie search in `two_letter`'s language (`eng` as the
    /// three-letter code) for the file at `path`.
    fn movie_request(two_letter: &str, path: &str) -> SubtitleSearchRequest {
        SubtitleSearchRequest {
            language: "eng".to_owned(),
            two_letter_iso_language_name: Some(two_letter.to_owned()),
            media_path: Some(path.to_owned()),
            ..Default::default()
        }
    }

    /// An episode search, S02E05 of "Show", for the file at `path`.
    fn episode_request(path: &str) -> SubtitleSearchRequest {
        SubtitleSearchRequest {
            content_type: SubtitleMediaType::Episode,
            series_name: Some("Show".to_owned()),
            parent_index_number: Some(2),
            index_number: Some(5),
            ..movie_request("en", path)
        }
    }

    /// The `/subtitles` request lines `mock` saw.
    fn searches(mock: &ApiMock) -> Vec<String> {
        mock.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.starts_with("GET /subtitles"))
            .cloned()
            .collect()
    }

    /// The ids of `found`, in order.
    fn ids(found: &[RemoteSubtitleInfo]) -> Vec<&str> {
        found.iter().filter_map(|info| info.id.as_deref()).collect()
    }

    /// The plugin's `RequestHandlerTests.ComputeHash_Success` (which tests
    /// `AddQueryString`), plus `HttpUtility.UrlEncode`'s lowercase escapes of
    /// UTF-8 and of `/`, and the characters it keeps.
    #[rstest::rstest]
    #[case("/subtitles", &[("b", "c and d"), ("a", "1")], "/subtitles?a=1&b=c+and+d")]
    #[case("/subtitles", &[], "/subtitles")]
    #[case(
        "/subtitles",
        &[("Query", "Amélie/A_B-C.D!*(2001).MKV")],
        "/subtitles?query=am%c3%a9lie%2fa_b-c.d!*(2001).mkv"
    )]
    fn query_strings_are_built_as_the_plugin_builds_them(
        #[case] path: &str,
        #[case] params: &[(&str, &str)],
        #[case] expected: &str,
    ) {
        let params: Vec<_> = params
            .iter()
            .map(|&(name, value)| (name, value.to_owned()))
            .collect();
        assert_eq!(add_query_string(path, &params), expected);
    }

    /// gl-1462: `OpenSubtitleDownloader.GetLanguage` searches the request's
    /// two-letter code, with the regioned tags the API lists for bare `zh`
    /// and `pt`; `AddQueryString` lowercases it.
    #[rstest::rstest]
    #[case("et", "et")]
    #[case("cs", "cs")]
    #[case("sk", "sk")]
    #[case("bs", "bs")]
    #[case("en", "en")]
    #[case("zh", "zh-cn")]
    #[case("pt", "pt-pt")]
    #[tokio::test]
    async fn search_sends_the_two_letter_language(#[case] two_letter: &str, #[case] sent: &str) {
        let languages = ["et", "cs", "sk", "bs", "en", "zh-CN", "pt-PT"];
        let mock = search_api(10, &languages, no_results()).await;
        let (provider, _) = account_provider(&mock, "user");
        provider
            .search(&movie_request(two_letter, "/films/movie.strm"))
            .await
            .expect("search");
        assert_eq!(
            searches(&mock),
            [format!(
                "GET /subtitles?languages={sent}&query=movie.strm&type=movie"
            )]
        );
    }

    /// `GetLanguage` takes a code as the API's language list spells it, a
    /// regioned code falling back to its language. A code the list lacks,
    /// or a language with no two-letter code, is not searched. The list is
    /// read once; a refused read fails the search and is tried again next
    /// time.
    #[tokio::test]
    async fn search_checks_the_language_against_the_apis_list() {
        let mock = ApiMock::start(|_| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(10, "2100-01-01T00:00:00Z")]),
                (
                    "/infos/languages",
                    vec![
                        (403, "{}".to_owned()),
                        languages_reply(&["en", "pt", "zh-CN"]),
                    ],
                ),
                ("/subtitles", no_results()),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");
        provider
            .search(&movie_request("en", "/films/a.strm"))
            .await
            .expect_err("no language list");
        for two_letter in ["en", "pt", "zh", "et", ""] {
            let found = provider
                .search(&movie_request(two_letter, "/films/a.strm"))
                .await
                .expect("search");
            assert_eq!(found, [], "{two_letter}");
        }
        let unknown = SubtitleSearchRequest {
            two_letter_iso_language_name: None,
            ..movie_request("", "/films/a.strm")
        };
        assert_eq!(provider.search(&unknown).await.expect("search"), []);
        assert_eq!(
            searches(&mock),
            [
                "GET /subtitles?languages=en&query=a.strm&type=movie",
                "GET /subtitles?languages=pt&query=a.strm&type=movie",
                "GET /subtitles?languages=zh-cn&query=a.strm&type=movie",
            ]
        );
        assert_eq!(mock.count("GET /infos/languages"), 2);
    }

    /// `Search`'s parameters: the content `type`, then the IMDb id when the
    /// item has one, or else the media file's name and an episode's
    /// numbers, sorted by name and lowercased as `AddQueryString` builds
    /// them.
    #[rstest::rstest]
    #[case::movie_by_imdb_id(
        false,
        Some("tt0133093"),
        "GET /subtitles?imdb_id=133093&languages=en&type=movie"
    )]
    #[case::movie_by_file_name(
        false,
        None,
        "GET /subtitles?languages=en&query=the+matrix+(1999).strm&type=movie"
    )]
    #[case::episode_by_imdb_id(
        true,
        Some("tt0000042"),
        "GET /subtitles?imdb_id=42&languages=en&type=episode"
    )]
    #[case::episode_by_file_name(
        true,
        Some("not-a-number"),
        "GET /subtitles?episode_number=5&languages=en&query=the+matrix+(1999).strm&season_number=2&type=episode"
    )]
    #[tokio::test]
    async fn search_asks_for_the_imdb_id_or_the_file_name(
        #[case] episode: bool,
        #[case] imdb: Option<&str>,
        #[case] sent: &str,
    ) {
        let mock = search_api(10, &["en"], no_results()).await;
        let (provider, _) = account_provider(&mock, "user");
        let path = "/media/Films/The Matrix (1999).strm";
        let request = SubtitleSearchRequest {
            imdb_id: imdb.map(str::to_owned),
            ..if episode {
                episode_request(path)
            } else {
                movie_request("en", path)
            }
        };
        provider.search(&request).await.expect("search");
        assert_eq!(searches(&mock), [sent]);
    }

    /// A hashed file sends `moviehash`, and a perfect-match search adds
    /// `moviehash_match=only`, leaves out the file name (`d2bd9d1`) and keeps
    /// only the hash matches (`MatchFilter`).
    #[tokio::test]
    async fn a_perfect_match_search_sends_the_hash_and_keeps_its_matches() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("Movie.mkv");
        let mut bytes = vec![0u8; 131_072];
        bytes[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        bytes[131_064..].copy_from_slice(&2u64.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let page = search_page(
            1,
            1,
            &[
                movie_result(1),
                result(
                    2,
                    json!({ "feature_details": { "feature_type": "Movie" }, "moviehash_match": true }),
                ),
            ],
        );
        let mock = search_api(10, &["en"], vec![page]).await;
        let (provider, _) = account_provider(&mock, "user");
        let request = SubtitleSearchRequest {
            is_perfect_match: Some(true),
            ..movie_request("en", path.to_str().unwrap())
        };

        let found = provider.search(&request).await.expect("search");

        assert_eq!(ids(&found), ["srt-eng-2"]);
        assert_eq!(
            searches(&mock),
            [
                "GET /subtitles?languages=en&moviehash=0000000000020001&moviehash_match=only&type=movie"
            ]
        );
    }

    /// `d2bd9d1`: a perfect-match search of an episode sends its hash
    /// without the file name or the episode's numbers. Without a hash (a
    /// `.strm`, a file under 64 KiB) it sends nothing, not even the read of
    /// the language list.
    #[tokio::test]
    async fn a_perfect_match_search_sends_only_the_hash() {
        let temp = tempfile::tempdir().unwrap();
        let hashed = temp.path().join("Show S02E05.mkv");
        std::fs::write(&hashed, vec![0u8; 131_072]).unwrap();
        let small = temp.path().join("Show S02E06.mkv");
        std::fs::write(&small, b"too small to hash").unwrap();
        let mock = search_api(10, &["en"], no_results()).await;
        let (provider, _) = account_provider(&mock, "user");
        let perfect = |path: &std::path::Path| SubtitleSearchRequest {
            is_perfect_match: Some(true),
            ..episode_request(path.to_str().unwrap())
        };

        for path in [temp.path().join("Show S02E07.strm"), small] {
            assert_eq!(provider.search(&perfect(&path)).await.expect("search"), []);
        }
        assert_eq!(mock.count("GET /infos/languages"), 0);
        assert_eq!(mock.count("GET /subtitles"), 0);

        provider.search(&perfect(&hashed)).await.expect("search");
        assert_eq!(
            searches(&mock),
            [
                "GET /subtitles?languages=en&moviehash=0000000000020000&moviehash_match=only&type=episode"
            ]
        );
    }

    /// `0f420c3`: a search answered 429 finds nothing, and a run says so
    /// once a minute however many videos it searches. The first 429 asks
    /// for 300 seconds, so the rate limiter answers the other searches
    /// itself, unsent, naming the wait.
    #[tokio::test]
    async fn a_rate_limited_run_warns_once_a_minute() {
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
        let throttled = with_headers(
            429,
            "Retry-After: 300",
            r#"{"message":"Throttle limit reached. Retry later."}"#,
        );
        let mock = search_api(10, &["en"], vec![throttled]).await;
        let (provider, _) = account_provider(&mock, "user");
        let request = SubtitleSearchRequest {
            is_automated: true,
            ..movie_request("en", "/films/a.strm")
        };

        async {
            for _ in 0..50 {
                assert_eq!(provider.search(&request).await.expect("search"), []);
            }
            *provider.search_limit_logged.lock().unwrap() = std::time::Instant::now()
                .checked_sub(LIMIT_LOG_INTERVAL + std::time::Duration::from_secs(1));
            assert_eq!(provider.search(&request).await.expect("search"), []);
        }
        .with_subscriber(subscriber)
        .await;

        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        let warnings: Vec<_> = logs.lines().filter(|line| line.contains("WARN")).collect();
        assert_eq!(warnings.len(), 2, "one a minute:\n{logs}");
        assert!(warnings[0].contains("Throttle limit reached"), "{logs}");
        assert!(
            warnings[1].contains("Rate limited by OpenSubtitles, backing off for"),
            "{logs}"
        );
        assert!(!logs.contains("ERROR"), "{logs}");
        assert_eq!(mock.count("GET /subtitles"), 1);
    }

    /// `Search` reads every page and keeps a result only for a file of the
    /// item's own feature (`BadSubtitleFilter`, `MediaFilter`). It orders
    /// them by hash match, download count, rating and trusted uploader, and
    /// maps each result once, from its first file.
    #[tokio::test]
    async fn search_filters_orders_and_maps_every_page() {
        let movie = |imdb: i64| json!({ "feature_type": "Movie", "imdb_id": imdb });
        let pages = vec![
            search_page(
                1,
                2,
                &[
                    result(
                        1,
                        json!({ "feature_details": movie(133_093), "download_count": 5 }),
                    ),
                    result(
                        2,
                        json!({ "feature_details": { "feature_type": "Episode", "imdb_id": 133_093 } }),
                    ),
                    result(3, json!({ "feature_details": movie(42) })),
                    json!({ "feature_details": movie(133_093), "files": [] }),
                    json!({ "feature_details": movie(133_093), "files": [{ "file_name": "a.srt" }] }),
                    result(4, json!({ "download_count": 9 })),
                ],
            ),
            search_page(
                2,
                2,
                &[
                    result(
                        5,
                        json!({ "feature_details": movie(133_093), "moviehash_match": true, "download_count": 1 }),
                    ),
                    result(
                        6,
                        json!({ "feature_details": movie(133_093), "download_count": 5, "ratings": 8.0 }),
                    ),
                    json!({
                        "feature_details": movie(133_093),
                        "download_count": 5,
                        "ratings": 8.0,
                        "from_trusted": true,
                        "release": "The.Matrix.1999.1080p",
                        "comments": "synced",
                        "uploader": { "name": "alice" },
                        "upload_date": "2024-05-01T10:20:30Z",
                        "fps": 23.976,
                        "hearing_impaired": true,
                        "foreign_parts_only": false,
                        "machine_translated": false,
                        "ai_translated": true,
                        "files": [
                            { "file_id": 7, "file_name": "a.srt" },
                            { "file_id": 8, "file_name": "b.srt" }
                        ]
                    }),
                ],
            ),
        ];
        let mock = search_api(10, &["en"], pages).await;
        let (provider, _) = account_provider(&mock, "user");
        let request = SubtitleSearchRequest {
            imdb_id: Some("tt0133093".to_owned()),
            ..movie_request("en", "/films/movie.strm")
        };

        let found = provider.search(&request).await.expect("search");

        assert_eq!(
            ids(&found),
            ["srt-eng-5", "srt-eng-7-sdh", "srt-eng-6", "srt-eng-1"]
        );
        assert_eq!(
            found[1],
            RemoteSubtitleInfo {
                three_letter_iso_language_name: Some("eng".to_owned()),
                id: Some("srt-eng-7-sdh".to_owned()),
                provider_name: Some(PLUGIN_NAME.to_owned()),
                name: Some("The.Matrix.1999.1080p".to_owned()),
                format: Some("srt".to_owned()),
                author: Some("alice".to_owned()),
                comment: Some("synced".to_owned()),
                date_created: Some("2024-05-01T10:20:30Z".parse().unwrap()),
                community_rating: Some(8.0),
                frame_rate: Some(23.976),
                download_count: Some(5),
                is_hash_match: None,
                ai_translated: Some(true),
                machine_translated: Some(false),
                forced: Some(false),
                hearing_impaired: Some(true),
            }
        );
        // The plugin's non-nullable counts read an absent one as zero.
        assert_eq!(found[3].community_rating, Some(0.0));
        assert_eq!(found[3].frame_rate, Some(0.0));
        assert_eq!(
            searches(&mock),
            [
                "GET /subtitles?imdb_id=133093&languages=en&type=movie",
                "GET /subtitles?imdb_id=133093&languages=en&page=2&type=movie",
            ]
        );
    }

    /// A page that does not move on ends the search, where upstream would ask
    /// for it again forever. A page after the first that the API refuses fails
    /// the search, dropping the pages before it, as the plugin's failed
    /// `SearchSubtitlesAsync` does.
    #[tokio::test]
    async fn search_stops_at_a_page_that_does_not_move_on_or_fails() {
        let stuck = search_api(10, &["en"], vec![search_page(1, 3, &[movie_result(1)])]).await;
        let (provider, _) = account_provider(&stuck, "user");
        let found = provider
            .search(&movie_request("en", "/films/a.strm"))
            .await
            .expect("search");
        assert_eq!(ids(&found), ["srt-eng-1"]);
        assert_eq!(searches(&stuck).len(), 2);

        let pages = vec![
            search_page(1, 2, &[movie_result(1)]),
            (403, "{}".to_owned()),
        ];
        let failing = search_api(10, &["en"], pages).await;
        let (provider, _) = account_provider(&failing, "user");
        provider
            .search(&movie_request("en", "/films/a.strm"))
            .await
            .expect_err("a refused page");
        assert_eq!(searches(&failing).len(), 2);
    }

    /// An episode search keeps the results for its own season and episode.
    #[tokio::test]
    async fn an_episode_search_keeps_its_own_episode() {
        let episode = |season: i32, number: i32| json!({ "feature_type": "Episode", "season_number": season, "episode_number": number });
        let page = search_page(
            1,
            1,
            &[
                result(1, json!({ "feature_details": episode(2, 5) })),
                result(2, json!({ "feature_details": episode(2, 6) })),
                result(3, json!({ "feature_details": episode(1, 5) })),
                result(
                    4,
                    json!({ "feature_details": { "feature_type": "Movie", "season_number": 2, "episode_number": 5 } }),
                ),
            ],
        );
        let mock = search_api(10, &["en"], vec![page]).await;
        let (provider, _) = account_provider(&mock, "user");

        let found = provider
            .search(&episode_request("/tv/Show/e.strm"))
            .await
            .expect("search");

        assert_eq!(ids(&found), ["srt-eng-1"]);
    }

    /// `Search`'s early returns: an episode without its season, its number
    /// or its series name, or a video without a path, is not searched.
    #[tokio::test]
    async fn search_skips_an_episode_without_its_numbers_or_a_video_without_a_path() {
        let mock = search_api(10, &["en"], no_results()).await;
        let (provider, _) = account_provider(&mock, "user");
        let episode = episode_request("/tv/Show/e.strm");
        let skipped = [
            SubtitleSearchRequest {
                parent_index_number: None,
                ..episode.clone()
            },
            SubtitleSearchRequest {
                index_number: None,
                ..episode.clone()
            },
            SubtitleSearchRequest {
                series_name: Some(String::new()),
                ..episode.clone()
            },
            movie_request("en", ""),
            SubtitleSearchRequest {
                media_path: None,
                ..movie_request("en", "")
            },
        ];
        for request in &skipped {
            assert_eq!(provider.search(request).await.expect("search"), []);
        }
        assert_eq!(mock.count("GET /infos/languages"), 0);
        assert_eq!(mock.count("GET /subtitles"), 0);

        provider.search(&episode).await.expect("search");
        assert_eq!(
            mock.count("GET /subtitles"),
            1,
            "the whole episode is searched"
        );
    }

    /// `Search` logs the account in first, once for every search while the
    /// token lasts. An automated search finds nothing while the account's
    /// quota is spent, and nothing without an account, where upstream's
    /// `Login` throws; a manual search with an API key and no account
    /// still searches (gl-808).
    #[tokio::test]
    async fn automated_searches_stop_at_a_spent_quota_or_without_an_account() {
        let automated = SubtitleSearchRequest {
            is_automated: true,
            ..movie_request("en", "/films/a.strm")
        };
        let manual = movie_request("en", "/films/a.strm");
        let page = || vec![search_page(1, 1, &[movie_result(1)])];

        let spent = search_api(0, &["en"], page()).await;
        let (provider, _) = account_provider(&spent, "user");
        assert_eq!(provider.search(&automated).await.expect("search"), []);
        assert_eq!(spent.count("GET /subtitles"), 0);
        let logged = provider.state.lock().await.limit_logged;
        assert!(logged.is_some(), "the spent quota is logged");
        assert_eq!(provider.search(&automated).await.expect("search"), []);
        assert_eq!(
            provider.state.lock().await.limit_logged,
            logged,
            "at most once a minute"
        );
        let found = provider.search(&manual).await.expect("search");
        assert_eq!(ids(&found), ["srt-eng-1"], "a manual search still searches");
        assert_eq!(spent.count("POST /login"), 1);
        assert_eq!(spent.count("GET /infos/user"), 1);

        let keyed = search_api(10, &["en"], page()).await;
        let plugins = crate::plugin_config::tests_support::manager_with(
            PLUGIN_ID,
            br#"{"ApiKey":"key"}"#.to_vec(),
        );
        let provider = OpenSubtitlesProvider::new(plugins).with_base_url(&keyed.base_url);
        assert_eq!(provider.search(&automated).await.expect("search"), []);
        assert_eq!(keyed.count(""), 0);
        let found = provider.search(&manual).await.expect("search");
        assert_eq!(ids(&found), ["srt-eng-1"]);
        assert_eq!(keyed.count("POST /login"), 0);
    }

    /// B7, `GetLoginAsync` and `Search`: a refused login fails no search. A
    /// manual search goes on without a login (the search needs no token) and
    /// an automated one finds nothing. A refusal of the account itself (a 401,
    /// or a 400 for an e-mail username) saves `CredentialsInvalid`, and no
    /// login is tried until the settings are saved again; a `426` changes
    /// nothing; any other refusal, or a reply without a token, waits a minute,
    /// then two, before the next login.
    #[rstest::rstest]
    #[case::unauthorized(401, "{}", "user", true)]
    #[case::email_username(400, "{}", "user@example.com", true)]
    #[case::bad_request(400, "{}", "user", false)]
    #[case::forbidden(403, "{}", "user", false)]
    #[case::server_error(500, "{}", "user", false)]
    #[case::no_token(200, r#"{"token":""}"#, "user", false)]
    #[tokio::test]
    async fn a_refused_login_does_not_fail_the_search(
        #[case] status: u16,
        #[case] body: &'static str,
        #[case] username: &str,
        #[case] refuses_account: bool,
    ) {
        let mock = ApiMock::start(move |_| {
            vec![
                (
                    "/login",
                    vec![
                        (status, body.to_owned()),
                        (status, body.to_owned()),
                        login_reply(FUTURE_PAYLOAD),
                    ],
                ),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                ("/infos/languages", vec![languages_reply(&["en"])]),
                ("/subtitles", vec![search_page(1, 1, &[movie_result(1)])]),
            ]
        })
        .await;
        let (provider, plugins) = account_provider(&mock, username);
        let manual = movie_request("en", "/films/a.strm");
        let automated = SubtitleSearchRequest {
            is_automated: true,
            ..manual.clone()
        };

        let found = provider.search(&manual).await.expect("search");
        assert_eq!(ids(&found), ["srt-eng-1"], "searched without a login");
        assert_eq!(provider.search(&automated).await.expect("search"), []);
        assert_eq!(mock.count("GET /subtitles"), 1);
        assert_eq!(
            mock.count("POST /login"),
            1,
            "no login until the backoff passes"
        );

        if refuses_account {
            assert_eq!(credentials_invalid(&plugins).await, true);
            provider.lock_state().await.next_attempt = None;
            provider.search(&automated).await.expect("search");
            assert_eq!(
                mock.count("POST /login"),
                1,
                "no login with a refused account"
            );
            // The settings page's save clears the flag.
            plugins
                .set_plugin_configuration(
                    PLUGIN_ID,
                    format!(r#"{{"Username":"{username}","Password":"secret"}}"#).into_bytes(),
                )
                .await
                .unwrap();
            provider.configuration_changed();
            provider.search(&automated).await.expect("search");
            assert_eq!(mock.count("POST /login"), 2);
            return;
        }
        assert_eq!(credentials_invalid(&plugins).await, serde_json::Value::Null);
        let waits = |provider: &OpenSubtitlesProvider| {
            let state = provider.state.try_lock().unwrap();
            (
                state.failures,
                state.next_attempt.unwrap() - chrono::Utc::now(),
            )
        };
        let (failures, wait) = waits(&provider);
        assert_eq!(failures, 1);
        assert!(
            wait > chrono::TimeDelta::seconds(55) && wait <= MIN_LOGIN_BACKOFF,
            "{wait}"
        );

        // The minute passes: the next login fails again and waits two.
        provider.lock_state().await.next_attempt = None;
        provider.search(&automated).await.expect("search");
        assert_eq!(mock.count("POST /login"), 2);
        let (failures, wait) = waits(&provider);
        assert_eq!(failures, 2);
        assert!(wait > chrono::TimeDelta::seconds(115), "{wait}");

        // A login that succeeds clears the backoff.
        provider.lock_state().await.next_attempt = None;
        provider.search(&automated).await.expect("search");
        assert_eq!(mock.count("POST /login"), 3);
        let state = provider.lock_state().await;
        assert_eq!((state.failures, state.next_attempt), (0, None));
    }

    /// `OnLoginFailed`: a `426 Upgrade Required` neither backs off nor marks
    /// the credentials invalid. From then on nothing is sent (B8, `09fc500`):
    /// the next download fails with the update message before its login.
    #[tokio::test]
    async fn an_upgrade_required_login_leaves_the_backoff_alone() {
        let mock = ApiMock::start(|_| vec![("/login", vec![(426, "{}".to_owned())])]).await;
        let (provider, plugins) = account_provider(&mock, "user");

        let error = provider.get_subtitles("srt-en-1").await.expect_err("426");
        assert_eq!(error.message(), NO_LOGIN);
        let error = provider.get_subtitles("srt-en-1").await.expect_err("426");
        assert_eq!(error.message(), UPGRADE_REQUIRED);

        assert_eq!(mock.count("POST /login"), 1);
        assert_eq!(credentials_invalid(&plugins).await, serde_json::Value::Null);
        let state = provider.lock_state().await;
        assert_eq!((state.failures, state.next_attempt), (0, None));
    }

    /// B8, `09fc500`: once OpenSubtitles answers `426 Upgrade Required`,
    /// nothing more is sent until a restart. The login check answers `401`
    /// with the update message, searches find nothing and downloads fail.
    #[tokio::test]
    async fn an_upgrade_required_stops_every_request() {
        let mock = ApiMock::start(|_| vec![("/login", vec![(426, "{}".to_owned())])]).await;
        let (provider, _) = account_provider(&mock, "user");
        let account = br#"{"Username":"user","Password":"secret"}"#;

        for _ in 0..2 {
            let error = provider.validate_login(account).await.expect_err("426");
            assert!(
                matches!(&error, ServiceError::Unauthorized(m) if m == UPGRADE_REQUIRED),
                "{error:?}"
            );
        }
        let manual = movie_request("en", "/films/a.strm");
        assert_eq!(provider.search(&manual).await.expect("search"), []);
        let error = provider.get_subtitles("srt-en-1").await.expect_err("426");
        assert_eq!(error.message(), UPGRADE_REQUIRED);
        assert_eq!(mock.count(""), 1, "only the first login was sent");
    }

    /// B8, `ClientSideRateLimitedHandler`: a 429 asking for 10 seconds or
    /// less is waited out and the request sent again, a POST's included.
    #[tokio::test]
    async fn a_rate_limited_download_is_sent_again() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(20, "2100-01-01T00:00:00Z")]),
                (
                    "/download",
                    vec![
                        with_headers(429, "Retry-After: 0", "{}"),
                        download_reply(base, 19),
                    ],
                ),
                ("/file/", vec![(200, SRT.to_owned())]),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let subtitle = provider.get_subtitles("srt-en-1").await.expect("download");

        assert_eq!(subtitle.content, SRT.as_bytes());
        assert_eq!(mock.count("POST /download"), 2);
    }

    /// B8: a 429 asking for more than 10 seconds fails the request, and
    /// nothing is sent until it has passed: the next login check gets a 429
    /// that was never sent, whose `x-reason` is its message.
    #[tokio::test]
    async fn a_long_rate_limit_sends_nothing_until_it_passes() {
        let mock =
            ApiMock::start(|_| vec![("/login", vec![with_headers(429, "Retry-After: 300", "")])])
                .await;
        let (provider, _) = account_provider(&mock, "user");
        let account = br#"{"Username":"user","Password":"secret"}"#;

        let error = provider.validate_login(account).await.expect_err("429");
        assert_eq!(error.message(), "TooManyRequests - ");
        let error = provider.validate_login(account).await.expect_err("429");
        assert_eq!(
            error.message(),
            "TooManyRequests - Rate limited by OpenSubtitles, backing off for 300 more seconds"
        );
        assert_eq!(mock.count("POST /login"), 1);
    }

    /// `GetSubtitlesInternal`: a link that answers `200` with an empty file
    /// fails the download, and from then on automated searches skip that file
    /// (`BadSubtitleFilter`); a manual search still lists it. A link that
    /// answers any other status fails the download, and the file stays listed.
    #[tokio::test]
    async fn an_empty_download_is_skipped_by_automated_searches() {
        let mock = ApiMock::start(|base| {
            vec![
                ("/login", vec![login_reply(FUTURE_PAYLOAD)]),
                ("/infos/user", vec![user_reply(10, "2100-01-01T00:00:00Z")]),
                ("/infos/languages", vec![languages_reply(&["en"])]),
                (
                    "/download",
                    vec![
                        download_reply(base, 9),
                        (
                            200,
                            format!(r#"{{"link":"{base}/file/2.srt","remaining":8}}"#),
                        ),
                    ],
                ),
                ("/file/2", vec![(204, String::new())]),
                ("/file/", vec![(200, " \r\n".to_owned())]),
                (
                    "/subtitles",
                    vec![search_page(1, 1, &[movie_result(1), movie_result(2)])],
                ),
            ]
        })
        .await;
        let (provider, _) = account_provider(&mock, "user");

        let error = provider
            .get_subtitles("srt-eng-1")
            .await
            .expect_err("empty file");

        assert!(
            error
                .to_string()
                .contains("Subtitle with Id 1 could not be downloaded: OK - this is most likely a broken subtitle"),
            "{error}"
        );
        // Any other status fails the download too, and the file stays listed.
        let error = provider
            .get_subtitles("srt-eng-2")
            .await
            .expect_err("no content");
        assert_eq!(
            error.message(),
            "Subtitle with Id 2 could not be downloaded: NoContent"
        );
        let manual = movie_request("en", "/films/a.strm");
        let found = provider.search(&manual).await.expect("search");
        assert_eq!(ids(&found), ["srt-eng-1", "srt-eng-2"]);
        let automated = SubtitleSearchRequest {
            is_automated: true,
            ..manual
        };
        let found = provider.search(&automated).await.expect("search");
        assert_eq!(ids(&found), ["srt-eng-2"]);
    }

    /// gl-2025: the provider follows the OpenSubtitles plugin's enabled flag;
    /// a plugin the manager does not report leaves it on.
    #[tokio::test]
    async fn the_provider_follows_the_plugins_enabled_flag() {
        use crate::plugin_config::tests_support::{disabled_plugin, enabled_plugin, manager_with};
        let disabled = OpenSubtitlesProvider::new(disabled_plugin(PLUGIN_ID, b"{}".to_vec()));
        assert!(!disabled.is_enabled().await);
        assert!(
            OpenSubtitlesProvider::new(enabled_plugin(PLUGIN_ID))
                .is_enabled()
                .await
        );
        assert!(
            OpenSubtitlesProvider::new(manager_with(PLUGIN_ID, b"{}".to_vec()))
                .is_enabled()
                .await
        );
    }
}
