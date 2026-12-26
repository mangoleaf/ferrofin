//! [`FerrofinAuthorizationContext`] + [`FerrofinAuthService`] — request → auth-info.
//!
//! Port of `Jellyfin.Server.Implementations.Security.AuthorizationContext` (the
//! `IAuthorizationContext` implementation) and the trivial `IAuthService`
//! wrapper that promotes an unauthenticated request into an error.
//!
//! The context parses the `MediaBrowser` authorization header and the `ApiKey`
//! query parameter (plus the `Emby` scheme, the `X-Emby-Authorization`,
//! `X-Emby-Token` / `X-MediaBrowser-Token` headers and the `api_key` query
//! parameter when legacy authorization is enabled), then resolves the
//! token against the `Devices` and `ApiKeys` tables, filling in the client /
//! device / version fields the client omitted.
//!
//! Dependency-injection boundaries (per the Wave-4 rule):
//! - the user lookup goes through the injected [`UserManager`] trait object;
//! - server-identity fallbacks for the api-key branch use the injected
//!   [`ServerApplicationHost`] (friendly name) plus a `system_id` /
//!   `server_version` supplied by the composition root, because the host trait
//!   does not surface those two as synchronous getters;
//! - `EnableLegacyAuthorization` is read from the injected
//!   [`ServerConfigurationManager`].
//!
//! Faithful port simplifications:
//! - the C# per-request `HttpContext.Items["AuthorizationInfo"]` cache is dropped
//!   (the HTTP layer, Wave 7, may cache the resolved value itself);
//! - token freshness bookkeeping is preserved: a device seen more than
//!   `DEVICE_ACTIVITY_REFRESH_MINUTES` ago, or reporting a changed
//!   device-name/app-version, has its row updated (skipping cast receivers,
//!   matching upstream `allowTokenInfoUpdate`).

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use ferrofin_db::Database;
use ferrofin_db::entities::security::{ApiKeyEntity, DeviceEntity};
use ferrofin_db::sql;
use ferrofin_db::store::datetime_to_db;
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;
use uuid::Uuid;

use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::UserManager;
use ferrofin_traits::net::{AuthService, AuthorizationContext, RequestContext};
use ferrofin_traits::options::AuthorizationInfo;
use ferrofin_traits::system::ServerApplicationHost;

use crate::auth_cache::AuthCache;
use crate::db_error::db_err;

/// How stale a device's `DateLastActivity` may be before a request touch
/// refreshes it (C# `> 3` minutes). Beyond this window the device row's
/// last-activity timestamp is rewritten to now.
const DEVICE_ACTIVITY_REFRESH_MINUTES: i64 = 3;

/// The most bytes kept of the authorization header's `DeviceId`; a longer one
/// is cut, never refused.
///
/// Each session, sign-in's `Devices` row and Quick Connect request keeps copies
/// of the header's client strings for hours or for good, and upstream bounds
/// them only by the header's 32 KB. The longest id found in a client is 396
/// bytes (jellyfin-web on a TitanOS TV) and ends in the timestamp that tells
/// two such TVs apart, so the limit stays well above it. A fixed constant, not
/// a setting (owner decision, gl-1491, 2026-12-23).
const MAX_DEVICE_ID_BYTES: usize = 1024;

/// The most bytes kept of the header's `Client`, `Device` and `Version`, as
/// [`MAX_DEVICE_ID_BYTES`] is for its `DeviceId`: tens of characters in every
/// client checked.
const MAX_CLIENT_FIELD_BYTES: usize = 256;

/// The concrete authorization context.
#[derive(Clone)]
pub struct FerrofinAuthorizationContext {
    db: Database,
    user_manager: Arc<dyn UserManager>,
    application_host: Arc<dyn ServerApplicationHost>,
    configuration_manager: Arc<dyn ServerConfigurationManager>,
    /// The server's unique id (C# `IServerApplicationHost.SystemId`), used as the
    /// api-key device-id fallback. Injected because the host trait has no
    /// synchronous getter for it.
    system_id: String,
    /// The server's version string (C#
    /// `IServerApplicationHost.ApplicationVersionString`), the api-key version
    /// fallback. Injected for the same reason.
    server_version: String,
    /// The shared token-resolution cache (see [`AuthCache`]): drops the
    /// two-query-per-request floor on the authenticated hot path. The
    /// composition root installs the instance the user/device managers clear
    /// on auth-relevant mutations; the default (private) instance is only for
    /// tests and still TTL-correct.
    auth_cache: Arc<AuthCache>,
}

impl std::fmt::Debug for FerrofinAuthorizationContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinAuthorizationContext")
            .field("system_id", &self.system_id)
            .finish_non_exhaustive()
    }
}

impl FerrofinAuthorizationContext {
    /// Creates the authorization context over its dependencies.
    #[must_use]
    pub fn new(
        db: Database,
        user_manager: Arc<dyn UserManager>,
        application_host: Arc<dyn ServerApplicationHost>,
        configuration_manager: Arc<dyn ServerConfigurationManager>,
        system_id: impl Into<String>,
        server_version: impl Into<String>,
    ) -> Self {
        Self {
            db,
            user_manager,
            application_host,
            configuration_manager,
            system_id: system_id.into(),
            server_version: server_version.into(),
            auth_cache: Arc::new(AuthCache::default()),
        }
    }

    /// Installs the shared [`AuthCache`] (composition root only) — the same
    /// instance must be handed to the user/device managers so their mutations
    /// invalidate what this context serves.
    #[must_use]
    pub fn with_auth_cache(mut self, auth_cache: Arc<AuthCache>) -> Self {
        self.auth_cache = auth_cache;
        self
    }

    /// Whether legacy (Emby-era) authorization is enabled in the current
    /// configuration, gating the legacy header/query fallbacks.
    async fn legacy_authorization_enabled(&self) -> Result<bool, ServiceError> {
        Ok(self
            .configuration_manager
            .configuration()
            .await?
            .enable_legacy_authorization)
    }

    /// Resolves the access token from the parsed auth header fields, then the
    /// legacy headers / query parameters (the latter gated on legacy auth).
    ///
    /// `legacy` is the already-resolved `EnableLegacyAuthorization` flag: the
    /// caller reads it once per request so this path never re-clones the whole
    /// [`ferrofin_model::configuration::ServerConfiguration`].
    fn resolve_token(
        request: &RequestContext,
        header_token: Option<String>,
        legacy: bool,
    ) -> Option<String> {
        if let Some(token) = header_token.filter(|t| !t.is_empty()) {
            return Some(token);
        }

        if legacy {
            for header in ["X-Emby-Token", "X-MediaBrowser-Token"] {
                if let Some(token) = request.header(header).filter(|t| !t.is_empty()) {
                    return Some(token.to_owned());
                }
            }
        }

        if let Some(token) = query_value(request, "ApiKey").filter(|t| !t.is_empty()) {
            return Some(token.into_owned());
        }
        if let Some(token) = query_value(request, "api_key").filter(|t| legacy && !t.is_empty()) {
            return Some(token.into_owned());
        }
        None
    }

    /// Reads the (single) authorization header C# `GetAuthorizationDictionary`
    /// parses: `Authorization`, or `X-Emby-Authorization` when legacy auth is
    /// enabled and `Authorization` is absent or empty.
    ///
    /// Takes the pre-resolved `legacy` flag for the same reason as
    /// [`Self::resolve_token`].
    fn authorization_header(request: &RequestContext, legacy: bool) -> Option<&str> {
        // `string.IsNullOrEmpty(StringValues)` joins the nonempty values, so a
        // repeated `Authorization` is empty only when every copy is.
        if legacy
            && request
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("Authorization"))
                .all(|(_, value)| value.is_empty())
        {
            return request.header("X-Emby-Authorization");
        }
        request.header("Authorization")
    }

    /// Resolves a device token from the database into the auth info,
    /// refreshing stale/changed device rows (C# device branch), and caches it.
    /// Returns `true` when the token matched a device. `generation` is
    /// [`AuthCache::generation`], captured by the caller before any database
    /// read of this request.
    async fn resolve_device_token(
        &self,
        info: &mut AuthorizationInfo,
        token: &str,
        generation: u64,
    ) -> Result<bool, ServiceError> {
        // `generation` was captured BEFORE the read below: everything from
        // here to the `put` at the tail is in-flight work over a device row
        // that a concurrent logout/delete/rename may revoke. Storing that read
        // afterwards would resurrect the revoked token for a full TTL; tagging
        // the write with the generation makes the cache drop it instead.
        let Some(mut device) = self.device_by_token(token).await? else {
            return Ok(false);
        };

        info.is_authenticated = true;
        let mut update = false;

        if info.client.as_deref().unwrap_or("").trim().is_empty() {
            info.client = Some(device.app_name.clone());
        }
        if info.device_id.as_deref().unwrap_or("").trim().is_empty() {
            info.device_id = Some(device.device_id.clone());
        }

        // Casting devices share a token; don't rewrite the row from their reports.
        let allow_update = !info
            .client
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("chromecast");

        // `string.IsNullOrWhiteSpace` picks the stored value; any other is
        // compared and kept as sent, its spaces included.
        match info
            .device
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        {
            None => info.device = Some(device.device_name.clone()),
            Some(name)
                if !equals_ordinal_ignore_case(name, &device.device_name) && allow_update =>
            {
                update = true;
                device.device_name = name.to_owned();
            }
            _ => {}
        }

        match info
            .version
            .as_deref()
            .filter(|version| !version.trim().is_empty())
        {
            None => info.version = Some(device.app_version.clone()),
            Some(version)
                if !equals_ordinal_ignore_case(version, &device.app_version) && allow_update =>
            {
                update = true;
                device.app_version = version.to_owned();
            }
            _ => {}
        }

        // `TotalMinutes > 3` is fractional: `num_minutes` would truncate to 4.
        if Utc::now() - device.date_last_activity
            > chrono::TimeDelta::minutes(DEVICE_ACTIVITY_REFRESH_MINUTES)
        {
            device.date_last_activity = Utc::now();
            update = true;
        }

        info.user = match Uuid::parse_str(&device.user_id) {
            Ok(id) => self.user_manager.get_user_by_id(id).await?.map(Arc::new),
            Err(_) => None,
        };

        if let Some(user) = &info.user {
            info.user_policy = Some(Arc::new(
                self.user_manager
                    .get_user_dto(user, None)
                    .await?
                    .policy
                    .ok_or_else(|| ServiceError::unauthorized("User policy is unavailable."))?,
            ));
        }

        // `UpdateDevice` leaves `DateModified` at the creation instant.
        if update {
            self.update_device(&device).await?;
        }
        // Cache the row exactly as it now exists (post-refresh), so a hit
        // serves what a re-read would.
        self.auth_cache.put(
            generation,
            token,
            device,
            info.user.clone(),
            info.user_policy.clone(),
        );
        Ok(true)
    }

    /// Fills the auth info for the api key named `name` (C# api-key branch).
    /// C# also sets `Token = key.AccessToken`: the same string as the request's
    /// token, which the key was matched on exactly.
    fn resolve_api_key(&self, info: &mut AuthorizationInfo, name: String) {
        info.is_authenticated = true;
        info.client = Some(name);
        if info.device_id.as_deref().unwrap_or("").trim().is_empty() {
            info.device_id = Some(self.system_id.clone());
        }
        if info.device.as_deref().unwrap_or("").trim().is_empty() {
            // C# `AuthorizationContext`: `authInfo.Device = _serverApplicationHost.Name`
            // (the product name), not the friendly name.
            info.device = Some(self.application_host.name());
        }
        if info.version.as_deref().unwrap_or("").trim().is_empty() {
            info.version = Some(self.server_version.clone());
        }
        info.is_api_key = true;
    }

    /// Looks up the most-recently-active device row bearing this access token,
    /// the newest of those that tie.
    async fn device_by_token(&self, token: &str) -> Result<Option<DeviceEntity>, ServiceError> {
        sql::query_as::<DeviceEntity>(
            r#"SELECT * FROM "Devices" WHERE "AccessToken" = ?1
               ORDER BY "DateLastActivity" DESC, "Id" DESC LIMIT 1"#,
        )
        .bind(token)
        .fetch_optional(self.db.pool())
        .await
        .map_err(db_err)
    }

    /// Looks up the api-key row bearing this access token.
    async fn api_key_by_token(&self, token: &str) -> Result<Option<ApiKeyEntity>, ServiceError> {
        sql::query_as::<ApiKeyEntity>(r#"SELECT * FROM "ApiKeys" WHERE "AccessToken" = ?1 LIMIT 1"#)
            .bind(token)
            .fetch_optional(self.db.pool())
            .await
            .map_err(db_err)
    }

    /// Persists a device row's refreshed name/version/activity (C#
    /// `IDeviceManager.UpdateDevice`). Kept local so the context needs no
    /// `DeviceManager` handle just to write back the columns it touched.
    async fn update_device(&self, device: &DeviceEntity) -> Result<(), ServiceError> {
        sql::query(
            r#"UPDATE "Devices" SET
                "DeviceName" = ?2, "AppVersion" = ?3, "DateLastActivity" = ?4
               WHERE "Id" = ?1"#,
        )
        .bind(device.id)
        .bind(&device.device_name)
        .bind(&device.app_version)
        .bind(datetime_to_db(device.date_last_activity))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }
}

#[async_trait]
impl AuthorizationContext for FerrofinAuthorizationContext {
    async fn get_authorization_info(
        &self,
        request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        // The one configuration read of the request: every legacy fallback
        // below is gated on this flag, and re-reading it deep-clones the whole
        // `ServerConfiguration`.
        let legacy = self.legacy_authorization_enabled().await?;
        let header = Self::authorization_header(request, legacy);
        let mut parts = header
            .and_then(|h| parse_authorization_header(h, legacy))
            .unwrap_or_default();

        let mut info = AuthorizationInfo {
            device_id: parts.device_id.take(),
            device: parts.device.take(),
            client: parts.client.take(),
            version: parts.version.take(),
            token: None,
            is_api_key: false,
            user: None,
            user_policy: None,
            is_authenticated: false,
            // C# reads `HttpContext.GetNormalizedRemoteIP()` ambiently; the
            // portable seam carries it on the request context, so it rides
            // along on the resolved info for `RequestHelpers.GetSession`.
            remote_endpoint: request.remote_endpoint.clone(),
        };

        info.token = Self::resolve_token(request, parts.token.take(), legacy).map(Into::into);

        if !info.has_token() {
            return Ok(info);
        }
        let secret = info.token.clone().unwrap_or_default();
        let token = secret.expose();

        // Captured before any database read below (see `AuthCache::generation`).
        let generation = self.auth_cache.generation();
        // Device tokens take precedence over api keys (C# order). A cached
        // resolution answers without the database; the device row-refresh
        // bookkeeping is deliberately skipped on a hit — it re-runs on the next
        // TTL expiry, the same cadence Jellyfin's in-memory device map
        // effectively gives it. A token the cache knows matched no device skips
        // both reads: an api key's name, or a rejection.
        let api_key_name = if let Some((device, user, policy)) = self.auth_cache.get(token) {
            info.is_authenticated = true;
            fill_blank_client_fields(&mut info, &device);
            info.user = user;
            info.user_policy = policy;
            None
        } else if let Some(cached) = self.auth_cache.get_non_device(token) {
            cached
        } else if self
            .resolve_device_token(&mut info, token, generation)
            .await?
        {
            None
        } else {
            let name = self.api_key_by_token(token).await?.map(|key| key.name);
            self.auth_cache
                .put_non_device(generation, token, name.clone());
            name
        };
        if let Some(name) = api_key_name {
            self.resolve_api_key(&mut info, name);
        }
        // The HTTP middleware consumes this context directly, so the disabled
        // check must run here as well as through AuthService. Existing device
        // rows cannot keep a locked-out account authenticated.
        if info
            .user_policy
            .as_ref()
            .is_some_and(|policy| policy.is_disabled)
        {
            info.is_authenticated = false;
        }
        Ok(info)
    }
}

#[async_trait]
impl AuthService for FerrofinAuthorizationContext {
    async fn authenticate(
        &self,
        request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        let info = self.get_authorization_info(request).await?;
        if info.is_authenticated {
            Ok(info)
        } else {
            Err(ServiceError::unauthorized(
                "Request does not contain valid authentication credentials.",
            ))
        }
    }
}

/// A distinct newtype so the [`AuthService`] impl can be handed out
/// independently of the [`AuthorizationContext`] when the composition root wants
/// two separate `Arc<dyn _>` handles over the same logic. Delegates to the
/// wrapped [`FerrofinAuthorizationContext`].
#[derive(Clone, Debug)]
pub struct FerrofinAuthService {
    inner: FerrofinAuthorizationContext,
}

impl FerrofinAuthService {
    /// Wraps an existing authorization context as an [`AuthService`].
    #[must_use]
    pub fn new(inner: FerrofinAuthorizationContext) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl AuthService for FerrofinAuthService {
    async fn authenticate(
        &self,
        request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        self.inner.authenticate(request).await
    }
}

/// Fills the auth info's blank client/device fields from a device row — the
/// hit-path half of `resolve_device_token`'s defaults (the C# branch that only
/// *reads* the row; the rename/refresh half runs on cache misses only).
fn fill_blank_client_fields(
    info: &mut AuthorizationInfo,
    device: &ferrofin_db::entities::security::DeviceEntity,
) {
    if info.client.as_deref().unwrap_or("").trim().is_empty() {
        info.client = Some(device.app_name.clone());
    }
    if info.device_id.as_deref().unwrap_or("").trim().is_empty() {
        info.device_id = Some(device.device_id.clone());
    }
    if info.device.as_deref().unwrap_or("").trim().is_empty() {
        info.device = Some(device.device_name.clone());
    }
    if info.version.as_deref().unwrap_or("").trim().is_empty() {
        info.version = Some(device.app_version.clone());
    }
}

/// Reads a query-string parameter, case-insensitively on the decoded key.
/// `AuthorizationContext.cs` assigns `IQueryCollection`'s `StringValues` to a
/// string, joining nonempty values instead of taking `FirstValue`. Preserve
/// that behavior now that the router leaves raw URIs intact.
fn query_value<'r>(request: &'r RequestContext, key: &str) -> Option<Cow<'r, str>> {
    let query = request.query_string.as_deref()?;
    let mut values = query.split('&').filter_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (url_decode(k).eq_ignore_ascii_case(key) && !v.is_empty()).then(|| url_decode(v))
    });
    let mut value = values.next()?;
    for next in values {
        let joined = value.to_mut();
        joined.push(',');
        joined.push_str(&next);
    }
    Some(value)
}

/// The five authorization-header fields Ferrofin consumes (C# reads exactly
/// these out of `GetParts`' dictionary). Holding them in a struct instead of a
/// `HashMap<String, String>` keeps the per-request cost to at most one
/// allocation per *present* field — no map, no owned keys, and nothing at all
/// for parts the server never reads.
///
/// Keys are matched **case-sensitively**, matching the ordinal
/// `Dictionary<string, string>` lookups upstream (and the previous map).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct AuthorizationParts {
    /// `DeviceId="…"`.
    device_id: Option<String>,
    /// `Device="…"` (the device's display name).
    device: Option<String>,
    /// `Client="…"`.
    client: Option<String>,
    /// `Version="…"`.
    version: Option<String>,
    /// `Token="…"` (the access token).
    token: Option<String>,
}

impl AuthorizationParts {
    /// Records one `key`/raw-`value` pair, URL-decoding the value, stripping
    /// its surrounding quotes and cutting a client string at its limit.
    /// Unrecognised keys are dropped.
    fn set(&mut self, key: &str, raw: &str) {
        let (slot, max) = match key {
            "DeviceId" => (&mut self.device_id, MAX_DEVICE_ID_BYTES),
            "Device" => (&mut self.device, MAX_CLIENT_FIELD_BYTES),
            "Client" => (&mut self.client, MAX_CLIENT_FIELD_BYTES),
            "Version" => (&mut self.version, MAX_CLIENT_FIELD_BYTES),
            "Token" => (&mut self.token, usize::MAX),
            _ => return,
        };
        let value = url_decode(raw.trim_matches('"'));
        *slot = Some(value[..value.floor_char_boundary(max)].to_owned());
    }
}

/// Parses a `MediaBrowser`/`Emby` authorization header into its component
/// fields (C# `GetAuthorization` + `GetParts`). Returns `None` when the scheme
/// name is missing or is not a recognised scheme (`Emby` only when `legacy`).
fn parse_authorization_header(header: &str, legacy: bool) -> Option<AuthorizationParts> {
    let (scheme, rest) = header.split_once(' ')?;
    let valid = scheme.eq_ignore_ascii_case("MediaBrowser")
        || (legacy && scheme.eq_ignore_ascii_case("Emby"));
    if !valid {
        return None;
    }
    Some(parse_parts(rest))
}

/// Parses the comma-separated `Key="Value"` parts of an authorization header
/// (C# `GetParts`), URL-decoding each value and honouring quoted values that may
/// themselves contain commas.
///
/// Scans `header.as_bytes()` and slices the original `&str`. Every byte the
/// state machine reacts to (`"`, `,`, `=`) is ASCII, and UTF-8 continuation
/// bytes are all `>= 0x80`, so a byte scan visits exactly the same decision
/// points a `char` scan did and every recorded offset lands on a character
/// boundary — the slicing is infallible and the parse is byte-for-byte the one
/// the `Vec<char>` version produced.
fn parse_parts(header: &str) -> AuthorizationParts {
    let mut result = AuthorizationParts::default();
    let bytes = header.as_bytes();
    let mut escaped = false;
    let mut start = 0usize;
    let mut key: &str = "";

    for (i, &token) in bytes.iter().enumerate() {
        match token {
            // A quote toggles the escape state; a comma closes a value only when
            // not inside quotes (mirrors the C# `escaped` XOR bookkeeping).
            b'"' => escaped = !escaped,
            b',' if !escaped => {
                if start < i {
                    result.set(key, &header[start..i]);
                    key = "";
                }
                start = i + 1;
            }
            b'=' if !escaped => {
                key = header[start..i].trim();
                start = i + 1;
            }
            _ => {}
        }
    }

    if start < bytes.len() {
        result.set(key, &header[start..]);
    }
    result
}

/// Minimal `application/x-www-form-urlencoded` decoder for header/query values:
/// `+` → space and `%XX` → byte, leaving anything malformed as-is. Sufficient
/// for the client/device/version/token fields Jellyfin sends.
///
/// Borrows when there is nothing to decode — the overwhelmingly common case for
/// the auth header on every request — so the hot path allocates only for values
/// that really are encoded.
fn url_decode(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    if !bytes.iter().any(|b| matches!(b, b'+' | b'%')) {
        return Cow::Borrowed(input);
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    // Two hex digits are always in `0..=255`, so this never fails.
                    out.push(u8::try_from(hi * 16 + lo).unwrap_or(b'?'));
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration_manager::default_server_configuration;
    use crate::user_manager::FerrofinUserManager;
    use chrono::Utc;
    use ferrofin_db::Database;
    use ferrofin_model::configuration::ServerConfiguration;
    use ferrofin_traits::net::RequestContext as HostRequestContext;
    use ferrofin_traits::system::LocalApiAccess;
    use ferrofin_traits::system::ServerApplicationPaths;

    /// A minimal [`ServerConfigurationManager`] returning a fixed configuration;
    /// only [`configuration`](ServerConfigurationManager::configuration) is
    /// exercised by the authorization context.
    struct FakeConfig {
        config: ServerConfiguration,
        /// How many times the whole `ServerConfiguration` was deep-cloned out
        /// of this manager — the cost finding #8 is about.
        reads: std::sync::atomic::AtomicUsize,
    }

    impl FakeConfig {
        fn new(config: ServerConfiguration) -> Self {
            Self {
                config,
                reads: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn reads(&self) -> usize {
            self.reads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ServerConfigurationManager for FakeConfig {
        fn application_paths(&self) -> Arc<dyn ServerApplicationPaths> {
            unreachable!("not used by the authorization context")
        }

        async fn configuration(&self) -> Result<Arc<ServerConfiguration>, ServiceError> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Arc::new(self.config.clone()))
        }

        async fn update_configuration(
            &self,
            _configuration: &ServerConfiguration,
        ) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
            Ok(ferrofin_model::branding::BrandingOptions::default())
        }

        async fn update_branding(
            &self,
            _branding: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A minimal [`ServerApplicationHost`] exposing only the friendly name the
    /// api-key branch reads; the remaining methods are unreachable in these tests.
    struct FakeHost {
        name: String,
    }

    #[async_trait]
    impl LocalApiAccess for FakeHost {
        async fn get_api_url_for_local_access(&self) -> Result<String, ServiceError> {
            unreachable!()
        }
    }

    #[async_trait]
    impl ServerApplicationHost for FakeHost {
        fn core_startup_has_completed(&self) -> bool {
            true
        }
        fn http_port(&self) -> u16 {
            8096
        }
        fn https_port(&self) -> u16 {
            8920
        }
        fn listen_with_https(&self) -> bool {
            false
        }
        fn name(&self) -> String {
            "Jellyfin Server".to_owned()
        }
        fn friendly_name(&self) -> String {
            self.name.clone()
        }
        fn base_url(&self) -> String {
            String::new()
        }
        async fn get_smart_api_url(
            &self,
            _request: &HostRequestContext,
        ) -> Result<String, ServiceError> {
            unreachable!()
        }
        async fn get_smart_api_url_for_peer(
            &self,
            _peer: std::net::IpAddr,
        ) -> Result<String, ServiceError> {
            self.get_smart_api_url(&RequestContext::default()).await
        }
    }

    #[test]
    fn parses_authorization_header_parts() {
        let header = r#"MediaBrowser Client="Web", Device="Firefox", DeviceId="abc", Version="1.2", Token="tok""#;
        let parts = parse_authorization_header(header, false).expect("parsed");
        assert_eq!(parts.client.as_deref(), Some("Web"));
        assert_eq!(parts.device.as_deref(), Some("Firefox"));
        assert_eq!(parts.device_id.as_deref(), Some("abc"));
        assert_eq!(parts.version.as_deref(), Some("1.2"));
        assert_eq!(parts.token.as_deref(), Some("tok"));
    }

    #[test]
    fn rejects_unknown_scheme_and_emby_without_legacy() {
        assert!(parse_authorization_header("Bearer abc", true).is_none());
        assert!(parse_authorization_header(r#"Emby Token="t""#, false).is_none());
        assert!(parse_authorization_header(r#"Emby Token="t""#, true).is_some());
        // No space at all → no scheme → rejected outright.
        assert!(parse_authorization_header("MediaBrowser", false).is_none());
        assert!(parse_authorization_header("", false).is_none());
    }

    #[test]
    fn url_decode_handles_plus_and_percent() {
        assert_eq!(url_decode("a+b"), "a b");
        assert_eq!(url_decode("a%20b"), "a b");
        assert_eq!(url_decode("bad%zz"), "bad%zz");
        // Nothing to decode → borrowed, not a fresh allocation.
        assert!(matches!(
            url_decode("plain value"),
            Cow::Borrowed("plain value")
        ));
        assert!(matches!(url_decode("a+b"), Cow::Owned(_)));
        // A truncated escape at the very end is left verbatim (C# parity).
        assert_eq!(url_decode("tail%4"), "tail%4");
        assert_eq!(url_decode("%41%42"), "AB");
    }

    /// The parser's edge cases, asserted directly on the struct. These are the
    /// header shapes real clients (and hand-rolled scripts) actually send.
    #[test]
    fn parses_edge_case_header_shapes() {
        // Unquoted values, no spaces after the commas.
        let p = parse_authorization_header("MediaBrowser Client=Web,Device=TV,Token=t1", false)
            .expect("parsed");
        assert_eq!(p.client.as_deref(), Some("Web"));
        assert_eq!(p.device.as_deref(), Some("TV"));
        assert_eq!(p.token.as_deref(), Some("t1"));

        // Extra whitespace around a KEY is trimmed. Whitespace around a VALUE
        // is NOT — `trim_matches('"')` only strips quotes, so a padded value
        // keeps its padding and its quotes. That is the upstream C# behaviour
        // and clients never send it; pinned here so the rewrite can't quietly
        // "fix" it into a parity divergence.
        let p = parse_authorization_header(
            r#"MediaBrowser   Client = "Jellyfin Web" ,  Token = "t2""#,
            false,
        )
        .expect("parsed");
        assert_eq!(p.client.as_deref(), Some(r#" "Jellyfin Web" "#));
        assert_eq!(p.token.as_deref(), Some(r#" "t2"#));

        // A comma inside a quoted value does not split the value.
        let p = parse_authorization_header(
            r#"MediaBrowser Device="Smith, John's TV", Token="t3""#,
            false,
        )
        .expect("parsed");
        assert_eq!(p.device.as_deref(), Some("Smith, John's TV"));
        assert_eq!(p.token.as_deref(), Some("t3"));

        // Empty value → an empty string, not a missing field; and an empty
        // trailing segment is dropped rather than recorded.
        let p = parse_authorization_header(r#"MediaBrowser Client="", Token="t4","#, false)
            .expect("parsed");
        assert_eq!(p.client.as_deref(), Some(""));
        assert_eq!(p.token.as_deref(), Some("t4"));

        // Unknown keys are ignored, known ones still land.
        let p = parse_authorization_header(
            r#"MediaBrowser Bogus="x", Client="Web", DeviceProfile="y""#,
            false,
        )
        .expect("parsed");
        assert_eq!(p.client.as_deref(), Some("Web"));
        assert_eq!(
            p,
            AuthorizationParts {
                client: Some("Web".into()),
                ..Default::default()
            }
        );

        // Keys are case-SENSITIVE (ordinal, as upstream) — `token` is not `Token`.
        let p = parse_authorization_header(r#"MediaBrowser token="t5""#, false).expect("parsed");
        assert_eq!(p.token, None);

        // Percent/plus encoding is decoded in values.
        let p = parse_authorization_header(r#"MediaBrowser Device="Ken%27s+TV""#, false)
            .expect("parsed");
        assert_eq!(p.device.as_deref(), Some("Ken's TV"));

        // A value with no `=` at all contributes nothing (empty key).
        let p = parse_authorization_header("MediaBrowser garbage", false).expect("parsed");
        assert_eq!(p, AuthorizationParts::default());

        // Multibyte UTF-8 survives the byte scan intact.
        let p =
            parse_authorization_header(r#"MediaBrowser Device="Café — 日本", Token="t6""#, false)
                .expect("parsed");
        assert_eq!(p.device.as_deref(), Some("Café — 日本"));
        assert_eq!(p.token.as_deref(), Some("t6"));

        // A later duplicate wins, matching the map's insert semantics.
        let p = parse_authorization_header(r#"MediaBrowser Token="a", Token="b""#, false)
            .expect("parsed");
        assert_eq!(p.token.as_deref(), Some("b"));

        // A key is consumed by the value it introduced: a trailing key-less
        // segment must NOT be re-filed under the previous key (that would let a
        // malformed tail silently overwrite the token).
        let p =
            parse_authorization_header(r#"MediaBrowser Token="a", bare"#, false).expect("parsed");
        assert_eq!(p.token.as_deref(), Some("a"));
        let p = parse_authorization_header(r#"MediaBrowser Client="Web", Token"#, false)
            .expect("parsed");
        assert_eq!(p.client.as_deref(), Some("Web"));
        assert_eq!(p.token, None);
    }

    /// The client strings are cut where the header is parsed, the token never.
    #[rstest::rstest]
    #[case::device_id("DeviceId", 1024)]
    #[case::client("Client", 256)]
    #[case::device("Device", 256)]
    #[case::version("Version", 256)]
    fn an_over_long_client_string_is_cut_on_a_character_boundary(
        #[case] key: &str,
        #[case] max: usize,
    ) {
        let token = "t".repeat(4096);
        let parsed = |value: &str| {
            let header = format!(r#"MediaBrowser {key}="{value}", Token="{token}""#);
            let parts = parse_authorization_header(&header, false).expect("parsed");
            assert_eq!(parts.token.as_deref(), Some(token.as_str()));
            [parts.device_id, parts.client, parts.device, parts.version]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        };
        let whole = "x".repeat(max);
        assert_eq!(parsed(&whole), [whole.as_str()]);
        assert_eq!(parsed(&format!("{whole}yz")), [whole.as_str()]);
        // A two-byte character across the limit is dropped, not split.
        let short = "x".repeat(max - 1);
        assert_eq!(parsed(&format!("{short}é")), [short.as_str()]);
        // The limit is on the decoded value, so an escape is never split.
        assert_eq!(parsed(&"%C3%A9".repeat(max)), ["é".repeat(max / 2)]);
    }

    /// Verbatim copy of the pre-optimisation `Vec<char>` parser, kept as the
    /// parity oracle for the byte-scanning replacement. If the two ever
    /// disagree on any header shape below, the rewrite changed the trust
    /// boundary's behaviour and the differential test fails.
    fn oracle_parse_parts(header: &str) -> std::collections::HashMap<String, String> {
        let mut result = std::collections::HashMap::new();
        let chars: Vec<char> = header.chars().collect();
        let mut escaped = false;
        let mut start = 0usize;
        let mut key = String::new();

        let mut i = 0usize;
        while i < chars.len() {
            let token = chars[i];
            if token == '"' || token == ',' {
                let is_quote = token == '"';
                escaped = if is_quote { !escaped } else { escaped };
                if token == ',' && !escaped && start < i {
                    let raw: String = chars[start..i].iter().collect();
                    result.insert(
                        std::mem::take(&mut key),
                        url_decode(raw.trim_matches('"')).into_owned(),
                    );
                    start = i + 1;
                } else if token == ',' && !escaped {
                    start = i + 1;
                }
            } else if !escaped && token == '=' {
                let raw: String = chars[start..i].iter().collect();
                key = String::from(raw.trim());
                start = i + 1;
            }
            i += 1;
        }

        if start < i {
            let raw: String = chars[start..i].iter().collect();
            result.insert(key, url_decode(raw.trim_matches('"')).into_owned());
        }
        result
    }

    #[test]
    fn byte_scan_parser_matches_the_char_scan_oracle() {
        let corpus = [
            r#"Client="Web", Device="Firefox", DeviceId="abc", Version="1.2", Token="tok""#,
            "Client=Web,Device=TV,Token=t1",
            r#"   Client = "Jellyfin Web" ,  Token = "t2" "#,
            r#"Device="Smith, John's TV", Token="t3""#,
            r#"Client="", Token="t4","#,
            r#"Bogus="x", Client="Web", DeviceProfile="y""#,
            r#"token="t5""#,
            r#"Device="Ken%27s+TV""#,
            "garbage",
            "",
            ",,,,",
            "=",
            "==",
            r#"Token="unterminated"#,
            r#"Token=""""#,
            r#"Device="Café — 日本", Token="t6""#,
            r#"Device="日本,語", Client="Ünïcödé""#,
            r#"Token="a", Token="b""#,
            r#"Token="a", bare"#,
            r#"Client="Web", Token"#,
            r#"Client="Web",,Token="t""#,
            r#"Client="Web"Device="TV""#,
            r#"Token=a"b"c"#,
            "Client=,Device=,Token=",
            r#"Token   =   "  spaced  ""#,
            "Version=1.2.3, Client=Web",
            r#"DeviceId="%E6%97%A5", Token="t""#,
            r#"Client="a,b,c", Device="d,e", Token="f""#,
        ];

        for header in corpus {
            let expected = oracle_parse_parts(header);
            let actual = parse_parts(header);
            for (key, slot) in [
                ("DeviceId", &actual.device_id),
                ("Device", &actual.device),
                ("Client", &actual.client),
                ("Version", &actual.version),
                ("Token", &actual.token),
            ] {
                assert_eq!(
                    slot.as_deref(),
                    expected.get(key).map(String::as_str),
                    "key {key} diverged for header {header:?}"
                );
            }
        }
    }

    /// Builds a context over a database, wired to fake host/config dependencies.
    fn context(db: Database) -> FerrofinAuthorizationContext {
        context_with_config(
            db,
            Arc::new(FakeConfig::new(default_server_configuration())),
        )
        .0
    }

    /// Builds a context over a caller-supplied config manager, handing the
    /// manager back so a test can inspect how often it was read.
    fn context_with_config(
        db: Database,
        config: Arc<FakeConfig>,
    ) -> (FerrofinAuthorizationContext, Arc<FakeConfig>) {
        let host = Arc::new(FakeHost {
            name: "test-machine".to_owned(),
        });
        let users = Arc::new(FerrofinUserManager::new(db.clone()));
        let ctx = FerrofinAuthorizationContext::new(
            db,
            users,
            host,
            Arc::clone(&config) as Arc<dyn ServerConfigurationManager>,
            "sys-1",
            "10.9.0",
        );
        (ctx, config)
    }

    /// Builds a context whose configuration carries the given
    /// `EnableLegacyAuthorization` value — the single flag every Emby-era
    /// fallback on the auth path is gated on.
    fn context_with_legacy(db: Database, legacy: bool) -> FerrofinAuthorizationContext {
        let mut config = default_server_configuration();
        config.enable_legacy_authorization = legacy;
        context_with_config(db, Arc::new(FakeConfig::new(config))).0
    }

    /// A request carrying exactly one header.
    fn header_request(name: &str, value: &str) -> RequestContext {
        RequestContext {
            headers: vec![(name.to_owned(), value.to_owned())],
            ..Default::default()
        }
    }

    /// A request carrying exactly one query string.
    fn query_request(query: &str) -> RequestContext {
        RequestContext {
            query_string: Some(query.to_owned()),
            ..Default::default()
        }
    }

    /// Every Emby-era credential form the `EnableLegacyAuthorization` flag
    /// gates, each presenting the seeded device token (`dev-tok`) and nothing
    /// else — so whether the request authenticates *is* the flag's observable
    /// behaviour.
    fn legacy_credential_requests() -> Vec<(&'static str, RequestContext)> {
        vec![
            (
                "X-Emby-Token header",
                header_request("X-Emby-Token", "dev-tok"),
            ),
            (
                "X-MediaBrowser-Token header",
                header_request("X-MediaBrowser-Token", "dev-tok"),
            ),
            (
                "X-Emby-Authorization header",
                header_request("X-Emby-Authorization", r#"MediaBrowser Token="dev-tok""#),
            ),
            (
                "X-Emby-Authorization header beside an empty Authorization",
                RequestContext {
                    headers: vec![
                        ("Authorization".to_owned(), String::new()),
                        (
                            "X-Emby-Authorization".to_owned(),
                            r#"MediaBrowser Token="dev-tok""#.to_owned(),
                        ),
                    ],
                    ..Default::default()
                },
            ),
            (
                "Emby authorization scheme",
                header_request("Authorization", r#"Emby Token="dev-tok""#),
            ),
            ("api_key query parameter", query_request("api_key=dev-tok")),
        ]
    }

    /// Which header `GetAuthorizationDictionary` parses: `Authorization`
    /// unless legacy authorization is on and `string.IsNullOrEmpty` holds for
    /// it, which `StringValues` answers on its nonempty values joined.
    #[test]
    fn authorization_header_falls_back_only_when_every_authorization_is_empty() {
        let request = |headers: &[(&str, &str)]| RequestContext {
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Default::default()
        };
        let pick = FerrofinAuthorizationContext::authorization_header;
        let emby = ("X-Emby-Authorization", "emby");

        assert_eq!(
            pick(&request(&[("Authorization", ""), emby]), true),
            Some("emby")
        );
        assert_eq!(
            pick(&request(&[("Authorization", ""), emby]), false),
            Some("")
        );
        assert_eq!(pick(&request(&[emby]), true), Some("emby"));
        assert_eq!(pick(&request(&[emby]), false), None);
        assert_eq!(
            pick(
                &request(&[("Authorization", ""), ("Authorization", ""), emby]),
                true
            ),
            Some("emby"),
            "two empty values are empty"
        );
        // A nonempty second value makes the header present; C# then parses
        // its first value, the empty one (Jellyfin 12.4 answers 401).
        assert_eq!(
            pick(
                &request(&[("Authorization", ""), ("Authorization", "a"), emby]),
                true
            ),
            Some("")
        );
        assert_eq!(
            pick(&request(&[("Authorization", "a"), emby]), true),
            Some("a")
        );
    }

    /// The modern (non-legacy) credential forms, presenting the same token.
    /// These must resolve on BOTH sides of the flag — it gates the Emby-era
    /// fallbacks, it is not a global authentication switch.
    fn modern_credential_requests() -> Vec<(&'static str, RequestContext)> {
        vec![
            ("MediaBrowser Authorization header", token_request()),
            ("ApiKey query parameter", query_request("ApiKey=dev-tok")),
        ]
    }

    /// Legacy authorization ON: every Emby-era credential resolves the device
    /// token, and the modern forms keep working.
    ///
    /// A fresh context per case keeps the per-context `AuthCache` cold, so each
    /// assertion really re-runs token resolution.
    #[tokio::test]
    async fn legacy_authorization_enabled_accepts_emby_era_credentials() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x3a);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        for (label, request) in legacy_credential_requests()
            .into_iter()
            .chain(modern_credential_requests())
        {
            let ctx = context_with_legacy(db.clone(), true);
            let info = ctx.get_authorization_info(&request).await.expect("info");
            assert!(
                info.is_authenticated,
                "{label} must authenticate when legacy authorization is enabled"
            );
            assert_eq!(info.user_id(), uid, "{label} resolved the wrong user");
        }
    }

    /// Legacy authorization OFF: the same Emby-era credentials are refused —
    /// no token is even extracted from them — while the modern forms still
    /// authenticate. This is the negative half of the gate; without it the flag
    /// could be forced on (or removed) and nothing would notice.
    #[tokio::test]
    async fn legacy_authorization_disabled_rejects_emby_era_credentials() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x3b);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        for (label, request) in legacy_credential_requests() {
            let ctx = context_with_legacy(db.clone(), false);
            let info = ctx.get_authorization_info(&request).await.expect("info");
            assert!(
                !info.is_authenticated,
                "{label} must be refused when legacy authorization is disabled"
            );
            assert!(!info.has_token(), "{label} must not yield a token at all");
            assert!(
                matches!(
                    AuthService::authenticate(&ctx, &request).await,
                    Err(ServiceError::Unauthorized(_))
                ),
                "{label} must be a 401 through the auth service"
            );
        }

        for (label, request) in modern_credential_requests() {
            let ctx = context_with_legacy(db.clone(), false);
            let info = ctx.get_authorization_info(&request).await.expect("info");
            assert!(
                info.is_authenticated,
                "{label} must still authenticate with legacy authorization disabled"
            );
            assert_eq!(info.user_id(), uid, "{label} resolved the wrong user");
        }
    }

    /// Finding #8: the legacy-authorization flag is read ONCE per request.
    /// Re-reading it deep-clones the entire `ServerConfiguration` (policy,
    /// paths, every `Vec` and `Option` in it) on the authenticated hot path,
    /// which the header/token fallbacks used to do one or two extra times.
    #[tokio::test]
    async fn resolving_auth_reads_the_configuration_exactly_once() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x2c);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        // The worst case for the old code: no `Authorization` header at all, so
        // the header lookup, the parse gate and the token fallbacks each wanted
        // the flag. `api_key` is one of the legacy forms, so the flag is on.
        let bare = RequestContext {
            query_string: Some("api_key=dev-tok".to_owned()),
            ..Default::default()
        };
        let mut legacy_on = default_server_configuration();
        legacy_on.enable_legacy_authorization = true;
        let (ctx, config) = context_with_config(db.clone(), Arc::new(FakeConfig::new(legacy_on)));
        assert!(
            ctx.get_authorization_info(&bare)
                .await
                .unwrap()
                .is_authenticated
        );
        assert_eq!(
            config.reads(),
            1,
            "no-header request: one configuration read"
        );

        // And the common case: a full MediaBrowser header.
        let (ctx, config) = context_with_config(
            db.clone(),
            Arc::new(FakeConfig::new(default_server_configuration())),
        );
        assert!(
            ctx.get_authorization_info(&token_request())
                .await
                .unwrap()
                .is_authenticated
        );
        assert_eq!(config.reads(), 1, "header request: one configuration read");
    }

    #[tokio::test]
    async fn no_token_is_unauthenticated() {
        let db = crate::test_support::test_db().await;
        let ctx = context(db);
        let info = ctx
            .get_authorization_info(&RequestContext::default())
            .await
            .expect("info");
        assert!(!info.is_authenticated);
        assert!(!info.is_api_key);
    }

    #[tokio::test]
    async fn api_key_token_authenticates_with_server_fallbacks() {
        let db = crate::test_support::test_db().await;
        seed_api_key(&db, "key-tok", "Automation").await;

        let ctx = context(db);
        let request = RequestContext {
            headers: vec![(
                "Authorization".to_owned(),
                r#"MediaBrowser Token="key-tok""#.to_owned(),
            )],
            ..Default::default()
        };
        let info = ctx.get_authorization_info(&request).await.expect("info");
        assert!(info.is_authenticated);
        assert!(info.is_api_key);
        assert_eq!(info.client.as_deref(), Some("Automation"));
        assert_eq!(info.device_id.as_deref(), Some("sys-1"));
        assert_eq!(info.version.as_deref(), Some("10.9.0"));
        // C# `AuthorizationContext` fills a blank Device from
        // `_serverApplicationHost.Name` (the product name), not FriendlyName
        // (which is "test-machine" on this fake).
        assert_eq!(info.device.as_deref(), Some("Jellyfin Server"));
    }

    #[tokio::test]
    async fn device_token_authenticates_and_resolves_user() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(7);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        let ctx = context(db);
        let info = ctx
            .get_authorization_info(&token_request())
            .await
            .expect("info");
        assert!(info.is_authenticated);
        assert!(!info.is_api_key);
        assert_eq!(info.client.as_deref(), Some("Web"));
        assert_eq!(info.device.as_deref(), Some("Firefox"));
        assert_eq!(info.user_id(), uid);
    }

    /// The cut signs no one out: a device is found by its token, so one stored
    /// with a longer id before the cut still authenticates, and keeps its id.
    #[tokio::test]
    async fn a_token_stored_with_a_longer_device_id_still_authenticates() {
        use ferrofin_traits::devices::{DeviceManager as _, DeviceQuery};

        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x1491);
        crate::test_support::seed_user(&db, uid).await;
        let long = "d".repeat(3000);
        let now = Utc::now();
        let devices = crate::device_manager::FerrofinDeviceManager::new(db.clone());
        devices
            .create_device(&DeviceEntity {
                id: 0,
                access_token: "long-tok".to_owned(),
                app_name: "Web".to_owned(),
                app_version: "1.0".to_owned(),
                date_created: now,
                date_last_activity: now,
                date_modified: now,
                device_id: long.clone(),
                device_name: "Firefox".to_owned(),
                is_active: false,
                user_id: ferrofin_db::store::guid_to_db(uid),
            })
            .await
            .expect("device");

        let header = format!(r#"MediaBrowser DeviceId="{long}", Token="long-tok""#);
        let info = context(db)
            .get_authorization_info(&header_request("Authorization", &header))
            .await
            .expect("info");
        assert!(info.is_authenticated);
        assert_eq!(info.user_id(), uid);
        assert_eq!(info.device_id.as_deref(), Some(&long[..1024]));
        let stored = devices.get_devices(&DeviceQuery::default()).await;
        assert_eq!(stored.expect("devices").items[0].device_id, long);
    }

    /// Seeds an api-key row with the given token and key name (the name becomes
    /// the api-key branch's client fallback, so tests assert on it).
    async fn seed_api_key(db: &Database, token: &str, name: &str) {
        sql::query(
            r#"INSERT INTO "ApiKeys" ("AccessToken", "DateCreated", "DateLastActivity", "Name")
               VALUES (?1, ?2, ?2, ?3)"#,
        )
        .bind(token)
        .bind(datetime_to_db(Utc::now()))
        .bind(name)
        .execute(db.writer())
        .await
        .expect("insert api key");
    }

    /// Seeds the standard device row (`dev-tok` → user `uid`).
    async fn seed_device(db: &Database, uid: Uuid) {
        let now = Utc::now();
        seed_device_dated(db, uid, now, now).await;
    }

    /// [`seed_device`] with the row last active at `last_activity` and
    /// modified at `modified`.
    async fn seed_device_dated(
        db: &Database,
        uid: Uuid,
        last_activity: chrono::DateTime<Utc>,
        modified: chrono::DateTime<Utc>,
    ) {
        sql::query(
            r#"INSERT INTO "Devices"
               ("AccessToken", "AppName", "AppVersion", "DateCreated",
                "DateLastActivity", "DateModified", "DeviceId", "DeviceName",
                "IsActive", "UserId")
               VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, 1, ?8)"#,
        )
        .bind("dev-tok")
        .bind("Web")
        .bind("1.0")
        .bind(datetime_to_db(last_activity))
        .bind(datetime_to_db(modified))
        .bind("dev-1")
        .bind("Firefox")
        .bind(ferrofin_db::store::guid_to_db(uid))
        .execute(db.writer())
        .await
        .expect("insert device");
    }

    /// The `dev-tok` row's `(DeviceName, AppVersion, DateLastActivity,
    /// DateModified)`, the dates as stored text.
    async fn stored_device(db: &Database) -> (String, String, String, String) {
        use ferrofin_traits::devices::{DeviceManager as _, DeviceQuery};
        let devices = crate::device_manager::FerrofinDeviceManager::new(db.clone())
            .get_devices(&DeviceQuery::default())
            .await
            .expect("devices");
        let device = devices
            .items
            .into_iter()
            .find(|d| d.access_token == "dev-tok")
            .expect("device row");
        (
            device.device_name,
            device.app_version,
            datetime_to_db(device.date_last_activity),
            datetime_to_db(device.date_modified),
        )
    }

    /// `AuthorizationContext.cs` rewrites a reported device name and app
    /// version through `UpdateDevice`, which leaves `DateModified` at the
    /// creation instant the `Device` constructor gave it.
    #[tokio::test]
    async fn a_refresh_rewrites_name_and_version_but_not_date_modified() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x31);
        crate::test_support::seed_user(&db, uid).await;
        let modified = Utc::now() - chrono::TimeDelta::days(1);
        seed_device_dated(&db, uid, Utc::now(), modified).await;

        let request = header_request(
            "Authorization",
            r#"MediaBrowser Token="dev-tok", Device="Den TV", Version="2.0""#,
        );
        let info = context(db.clone())
            .get_authorization_info(&request)
            .await
            .expect("info");
        assert!(info.is_authenticated);

        let (name, version, _, stored_modified) = stored_device(&db).await;
        assert_eq!((name.as_str(), version.as_str()), ("Den TV", "2.0"));
        assert_eq!(stored_modified, datetime_to_db(modified));
    }

    /// `(DateTime.UtcNow - device.DateLastActivity).TotalMinutes > 3`: a
    /// fractional comparison, so a row idle 3½ minutes is refreshed and one
    /// idle just under 3 is not.
    #[tokio::test]
    async fn activity_is_refreshed_once_more_than_three_minutes_have_passed() {
        for (idle, refreshed) in [
            (chrono::TimeDelta::seconds(210), true),
            (chrono::TimeDelta::seconds(170), false),
        ] {
            let db = crate::test_support::test_db().await;
            let uid = Uuid::from_u128(0x32);
            crate::test_support::seed_user(&db, uid).await;
            let modified = Utc::now() - chrono::TimeDelta::days(1);
            let last_activity = Utc::now() - idle;
            seed_device_dated(&db, uid, last_activity, modified).await;

            let info = context(db.clone())
                .get_authorization_info(&token_request())
                .await
                .expect("info");
            assert!(info.is_authenticated);

            let (_, _, stored_activity, stored_modified) = stored_device(&db).await;
            assert_eq!(
                stored_activity != datetime_to_db(last_activity),
                refreshed,
                "idle {idle}"
            );
            assert_eq!(stored_modified, datetime_to_db(modified), "idle {idle}");
        }
    }

    fn token_request() -> RequestContext {
        RequestContext {
            headers: vec![(
                "Authorization".to_owned(),
                r#"MediaBrowser Token="dev-tok""#.to_owned(),
            )],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn bare_api_key_query_param_authenticates_a_user_token() {
        // Browser-initiated downloads carry the USER token as a query
        // parameter with no Authorization header — the only auth the request
        // has. `?ApiKey=<token>` always resolves like a header token;
        // `?api_key=<token>` is the Emby-era spelling, accepted only while
        // `EnableLegacyAuthorization` is on — which, as of 12.0, it is not by
        // default (`AuthorizationContext.cs:103-111`).
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x21);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        let modern = query_request("ApiKey=dev-tok");
        let legacy = query_request("api_key=dev-tok");

        // The fresh-install default: 12.0's `false`.
        let ctx = context(db.clone());
        let info = ctx.get_authorization_info(&modern).await.unwrap();
        assert!(info.is_authenticated, "query ApiKey user token accepted");
        assert_eq!(info.user_id(), uid);
        let info = ctx.get_authorization_info(&legacy).await.unwrap();
        assert!(
            !info.is_authenticated,
            "query api_key is refused by default (12.0)"
        );

        // A 10.11.8 configuration adopted with the flag on keeps both.
        let ctx = context_with_legacy(db.clone(), true);
        for request in [&modern, &legacy] {
            let info = ctx.get_authorization_info(request).await.unwrap();
            assert!(info.is_authenticated);
            assert_eq!(info.user_id(), uid);
        }
    }

    #[tokio::test]
    async fn query_credentials_use_string_values_semantics_not_scalar_binding() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x22);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;
        let ctx = context(db);

        for (query, token, authenticated) in [
            ("ApiKey=dev-tok&ApiKey=bad", Some("dev-tok,bad"), false),
            ("apikey=bad&APIKEY=dev-tok", Some("bad,dev-tok"), false),
            ("%41piKey=dev%2Dtok&ApiKey=bad", Some("dev-tok,bad"), false),
            (
                "ApiKey=dev-tok&ApiKey=dev-tok",
                Some("dev-tok,dev-tok"),
                false,
            ),
            ("ApiKey=&APIKEY=dev-tok", Some("dev-tok"), true),
            ("ApiKey&APIKEY=dev-tok&ApiKey=", Some("dev-tok"), true),
            ("%41piKey=dev%2Dtok", Some("dev-tok"), true),
            ("%2541piKey=ignored&ApiKey=dev-tok", Some("dev-tok"), true),
            ("ApiKey=&APIKEY", None, false),
        ] {
            let info = ctx
                .get_authorization_info(&query_request(query))
                .await
                .unwrap();
            assert_eq!(
                info.token
                    .as_ref()
                    .map(ferrofin_model::secret::Secret::expose),
                token,
                "{query}"
            );
            assert_eq!(info.is_authenticated, authenticated, "{query}");
        }

        let legacy = query_request("API_KEY=first&%61pi_key=second");
        assert_eq!(
            FerrofinAuthorizationContext::resolve_token(&legacy, None, false),
            None
        );
        assert_eq!(
            FerrofinAuthorizationContext::resolve_token(&legacy, None, true).as_deref(),
            Some("first,second")
        );
        assert_eq!(
            FerrofinAuthorizationContext::resolve_token(&legacy, Some("header".to_owned()), true)
                .as_deref(),
            Some("header")
        );
    }

    #[tokio::test]
    async fn cached_token_is_served_without_the_database_until_cleared() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(8);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let ctx = context(db.clone()).with_auth_cache(Arc::clone(&cache));

        // Miss → resolves from the DB and caches.
        let info = ctx.get_authorization_info(&token_request()).await.unwrap();
        assert!(info.is_authenticated);
        assert_eq!(cache.len(), 1);

        // Delete the row OUT-OF-BAND (no manager, no invalidation): within the
        // TTL the cache still answers — proof the DB is not being consulted.
        sql::query(r#"DELETE FROM "Devices""#)
            .execute(db.writer())
            .await
            .unwrap();
        let info = ctx.get_authorization_info(&token_request()).await.unwrap();
        assert!(info.is_authenticated, "hit served from cache");
        assert_eq!(info.user_id(), uid, "cached user rides along");

        // After a clear the DB is authoritative again → token is gone.
        cache.clear();
        let info = ctx.get_authorization_info(&token_request()).await.unwrap();
        assert!(!info.is_authenticated, "cleared cache falls through to DB");
    }

    #[tokio::test]
    async fn device_delete_revokes_cached_auth_immediately() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(9);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let ctx = context(db.clone()).with_auth_cache(Arc::clone(&cache));
        let devices = crate::device_manager::FerrofinDeviceManager::new(db.clone())
            .with_auth_cache(Arc::clone(&cache));

        assert!(
            ctx.get_authorization_info(&token_request())
                .await
                .unwrap()
                .is_authenticated
        );

        // Revoke through the manager — the shared cache must be dropped
        // synchronously, never waiting out the TTL.
        // The seeded row is Id=1; a literal entity avoids a fixture query.
        let device = ferrofin_db::entities::security::DeviceEntity {
            id: 1,
            access_token: "dev-tok".into(),
            app_name: "Web".into(),
            app_version: "1.0".into(),
            date_created: Utc::now(),
            date_last_activity: Utc::now(),
            date_modified: Utc::now(),
            device_id: "dev-1".into(),
            device_name: "Firefox".into(),
            is_active: true,
            user_id: uid.to_string(),
        };
        ferrofin_traits::devices::DeviceManager::delete_device(&devices, &device)
            .await
            .unwrap();
        let info = ctx.get_authorization_info(&token_request()).await.unwrap();
        assert!(!info.is_authenticated, "revoked token rejected immediately");
    }

    /// An API-key resolution is cached like a device token's: a key deleted
    /// behind the cache's back (a manager that does not share it) still
    /// answers within the TTL, proof that no database read ran.
    #[tokio::test]
    async fn an_api_key_resolution_is_served_from_the_cache() {
        use ferrofin_traits::security::ApiKeyManager as _;
        let db = crate::test_support::test_db().await;
        seed_api_key(&db, "key-tok", "sonarr").await;
        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let ctx = context(db.clone()).with_auth_cache(Arc::clone(&cache));
        let request = query_request("ApiKey=key-tok");

        let first = ctx.get_authorization_info(&request).await.unwrap();
        assert!(first.is_authenticated && first.is_api_key);
        assert_eq!(first.client.as_deref(), Some("sonarr"));

        crate::api_key_manager::FerrofinApiKeyManager::new(db.clone())
            .delete_api_key("key-tok")
            .await
            .unwrap();
        let hit = ctx.get_authorization_info(&request).await.unwrap();
        assert_eq!(hit, first, "the hit answers as the database read did");
    }

    /// A token or key with a NUL character is not the one without it.
    #[tokio::test]
    async fn a_nul_character_makes_another_token() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0xa0);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;
        seed_api_key(&db, "key-tok", "sonarr").await;
        let ctx = context(db);
        for (query, expected) in [
            ("ApiKey=%00dev-tok", false),
            ("ApiKey=dev%00-tok", false),
            ("ApiKey=dev-tok%00", false),
            ("ApiKey=%00key-tok", false),
            ("ApiKey=key%00-tok", false),
            ("ApiKey=key-tok%00", false),
            ("ApiKey=dev-tok", true),
            ("ApiKey=key-tok", true),
        ] {
            let info = ctx
                .get_authorization_info(&query_request(query))
                .await
                .unwrap();
            assert_eq!(info.is_authenticated, expected, "{query}");
        }
    }

    /// An API key deleted through the shared manager stops authenticating on
    /// the very next request, though its resolution was cached.
    #[tokio::test]
    async fn an_api_key_delete_revokes_its_cached_resolution_at_once() {
        use ferrofin_traits::security::ApiKeyManager as _;
        let db = crate::test_support::test_db().await;
        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let ctx = context(db.clone()).with_auth_cache(Arc::clone(&cache));
        let keys = crate::api_key_manager::FerrofinApiKeyManager::new(db.clone())
            .with_auth_cache(Arc::clone(&cache));
        keys.create_api_key("jellyseerr").await.unwrap();
        let listed = keys.get_api_keys().await.unwrap();
        let token = listed[0].access_token.clone().expect("token");
        let request = query_request(&format!("ApiKey={}", token.expose()));

        for _ in 0..2 {
            let info = ctx.get_authorization_info(&request).await.unwrap();
            assert!(info.is_authenticated && info.is_api_key);
        }
        assert_eq!(
            cache.get_non_device(token.expose()),
            Some(Some("jellyseerr".into()))
        );

        keys.delete_api_key(token.expose()).await.unwrap();
        let info = ctx.get_authorization_info(&request).await.unwrap();
        assert!(!info.is_authenticated, "a deleted key is rejected at once");
    }

    /// Two rows with one token and one activity date: the newer is the device,
    /// wherever the database holds them.
    #[tokio::test]
    async fn the_newer_of_two_rows_that_tie_has_the_token() {
        use ferrofin_traits::devices::DeviceManager as _;
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x9d);
        crate::test_support::seed_user(&db, uid).await;
        let now = Utc::now();
        for _ in 0..2 {
            seed_device_dated(&db, uid, now, now).await;
        }
        let rows = crate::device_repository::DeviceRepository::new(db.clone());
        let mut rows = rows.all_by_last_activity().await.expect("rows");
        rows.sort_by_key(|row| row.id);
        let devices = crate::device_manager::FerrofinDeviceManager::new(db.clone());
        let context = context(db);
        for moved in [false, true] {
            if moved {
                // PostgreSQL writes a changed row at the end of its table, and of its
                // indexes when a column of theirs changed.
                for access_token in ["other", "dev-tok"].map(str::to_owned) {
                    let row = DeviceEntity {
                        access_token,
                        ..rows[0].clone()
                    };
                    devices.update_device(&row).await.expect("update");
                }
            }
            let device = context.device_by_token("dev-tok").await.expect("read");
            assert_eq!(device.expect("device").id, rows[1].id, "moved: {moved}");
        }
    }

    /// A token that matched nothing is rejected from the cache: a device row
    /// written behind the cache's back stays rejected within the TTL. A device
    /// created through the shared manager is accepted on the next request.
    #[tokio::test]
    async fn an_unknown_token_is_rejected_from_the_cache_until_a_device_takes_it() {
        use ferrofin_traits::devices::DeviceManager as _;
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x9c);
        crate::test_support::seed_user(&db, uid).await;
        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let ctx = context(db.clone()).with_auth_cache(Arc::clone(&cache));
        let devices = crate::device_manager::FerrofinDeviceManager::new(db.clone())
            .with_auth_cache(Arc::clone(&cache));

        let info = ctx.get_authorization_info(&token_request()).await.unwrap();
        assert!(
            !info.is_authenticated,
            "no device or key bears the token yet"
        );
        seed_device(&db, uid).await;
        let info = ctx.get_authorization_info(&token_request()).await.unwrap();
        assert!(
            !info.is_authenticated,
            "the unknown outcome is served from cache"
        );

        let fresh_request = header_request("Authorization", r#"MediaBrowser Token="fresh-tok""#);
        let info = ctx.get_authorization_info(&fresh_request).await.unwrap();
        assert!(!info.is_authenticated);
        let mut fresh = ctx
            .device_by_token("dev-tok")
            .await
            .expect("token lookup")
            .expect("seeded device");
        fresh.access_token = "fresh-tok".into();
        fresh.device_id = "dev-fresh".into();
        devices.create_device(&fresh).await.expect("create");
        let info = ctx.get_authorization_info(&fresh_request).await.unwrap();
        assert!(info.is_authenticated, "a new device's token works at once");
        assert_eq!(info.user_id(), uid);
    }

    /// Deleting one device (a logout, or a returning device's login replacing
    /// its row) drops that token alone: another user's cached session stays
    /// warm instead of going back to the database.
    #[tokio::test]
    async fn a_device_delete_drops_only_its_own_token() {
        use ferrofin_traits::devices::DeviceManager as _;
        let db = crate::test_support::test_db().await;
        let (uid, other_uid) = (Uuid::from_u128(0x9a), Uuid::from_u128(0x9b));
        crate::test_support::seed_user(&db, uid).await;
        crate::test_support::seed_named_user(&db, other_uid, "other").await;
        seed_device(&db, uid).await;

        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let ctx = context(db.clone()).with_auth_cache(Arc::clone(&cache));
        let devices = crate::device_manager::FerrofinDeviceManager::new(db.clone())
            .with_auth_cache(Arc::clone(&cache));
        let mut other = ctx
            .device_by_token("dev-tok")
            .await
            .expect("token lookup")
            .expect("seeded device");
        other.access_token = "other-tok".into();
        other.device_id = "dev-2".into();
        other.user_id = ferrofin_db::store::guid_to_db(other_uid);
        devices.create_device(&other).await.expect("second device");
        let other_request = header_request("Authorization", r#"MediaBrowser Token="other-tok""#);
        for request in [token_request(), other_request.clone()] {
            assert!(
                ctx.get_authorization_info(&request)
                    .await
                    .unwrap()
                    .is_authenticated
            );
        }
        assert_eq!(cache.len(), 2);

        let device = ctx
            .device_by_token("dev-tok")
            .await
            .expect("token lookup")
            .expect("seeded device");
        devices.delete_device(&device).await.unwrap();

        let info = ctx.get_authorization_info(&token_request()).await.unwrap();
        assert!(
            !info.is_authenticated,
            "the deleted token is rejected at once"
        );
        assert!(
            cache.get("other-tok").is_some(),
            "the other user's cached session survives the delete"
        );
        let info = ctx.get_authorization_info(&other_request).await.unwrap();
        assert_eq!(info.user_id(), other_uid);
    }

    /// The read-through window: a request misses the cache and reads the (still
    /// valid) device row, the admin revokes the device while that request is
    /// mid-flight, and only then does the request store what it read. The
    /// revocation must still win.
    ///
    /// The interleaving is staged rather than scheduled — `resolve_device_token`
    /// has a user lookup and (on a name/version/activity refresh) a device write
    /// between its read and its `put`, and this test replays that order against
    /// the real revocation path. Without the generation tag on the write the
    /// deleted token authenticates for a full `AUTH_CACHE_TTL`.
    #[tokio::test]
    async fn a_revocation_beats_a_resolution_that_was_already_in_flight() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(0x9f);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let ctx = context(db.clone()).with_auth_cache(Arc::clone(&cache));
        let devices = crate::device_manager::FerrofinDeviceManager::new(db.clone())
            .with_auth_cache(Arc::clone(&cache));
        let device = ctx
            .device_by_token("dev-tok")
            .await
            .expect("token lookup")
            .expect("seeded device");

        // The in-flight request: it captured the generation and has read the
        // device row, but has not stored it yet.
        let generation = cache.generation();

        // Meanwhile the device is revoked through the real manager path.
        ferrofin_traits::devices::DeviceManager::delete_device(&devices, &device)
            .await
            .unwrap();

        // Now the in-flight request finishes and caches what it read.
        cache.put(generation, "dev-tok", device, None, None);

        let info = ctx.get_authorization_info(&token_request()).await.unwrap();
        assert!(
            !info.is_authenticated,
            "a revoked token must not be re-seated by a resolution that raced the revocation"
        );
    }

    #[tokio::test]
    async fn password_change_clears_cached_auth() {
        let db = crate::test_support::test_db().await;
        let uid = Uuid::from_u128(10);
        crate::test_support::seed_user(&db, uid).await;
        seed_device(&db, uid).await;

        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let ctx = context(db.clone()).with_auth_cache(Arc::clone(&cache));
        let users = FerrofinUserManager::new(db.clone()).with_auth_cache(Arc::clone(&cache));

        ctx.get_authorization_info(&token_request()).await.unwrap();
        assert_eq!(cache.len(), 1);

        ferrofin_traits::library::UserManager::change_password(&users, uid, "new-password-1")
            .await
            .unwrap();
        assert!(
            cache.is_empty(),
            "password change dropped every cached resolution"
        );
    }

    #[tokio::test]
    async fn saved_disable_and_lockout_reject_existing_cached_tokens() {
        use ferrofin_model::users::UserPolicy;
        let db = crate::test_support::test_db().await;
        let cache = Arc::new(AuthCache::default());
        let users = Arc::new(FerrofinUserManager::new(db.clone()).with_auth_cache(cache.clone()));
        let user = users.create_user("policy-user").await.unwrap();
        let uid = Uuid::parse_str(&user.id).unwrap();
        users.change_password(uid, "password").await.unwrap();
        seed_device(&db, uid).await;
        let mut ctx = context(db).with_auth_cache(cache);
        ctx.user_manager = users.clone();
        let request = token_request();
        let before = ctx.get_authorization_info(&request).await.unwrap();
        let hit = ctx.get_authorization_info(&request).await.unwrap();
        assert!(Arc::ptr_eq(
            before.user_policy.as_ref().unwrap(),
            hit.user_policy.as_ref().unwrap()
        ));
        let mut policy = UserPolicy {
            is_disabled: true,
            ..UserPolicy::default()
        };
        users.update_policy(uid, &policy).await.unwrap();
        for _ in 0..2 {
            assert!(
                !ctx.get_authorization_info(&request)
                    .await
                    .unwrap()
                    .is_authenticated
            );
            assert!(matches!(
                AuthService::authenticate(&ctx, &request).await,
                Err(ServiceError::Unauthorized(_))
            ));
        }
        policy.is_disabled = false;
        policy.is_hidden = true;
        policy.login_attempts_before_lockout = 2;
        users.update_policy(uid, &policy).await.unwrap();
        assert!(
            ctx.get_authorization_info(&request)
                .await
                .unwrap()
                .is_authenticated
        );
        assert!(
            users
                .authenticate_user("policy-user", "password", "127.0.0.1", true)
                .await
                .unwrap()
                .is_some(),
            "hidden users can log in by name"
        );
        for _ in 0..2 {
            assert!(
                users
                    .authenticate_user("policy-user", "wrong", "127.0.0.1", true)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        for _ in 0..2 {
            let locked = ctx.get_authorization_info(&request).await.unwrap();
            assert!(!locked.is_authenticated);
            assert!(locked.user_policy.unwrap().is_disabled);
        }
    }

    #[tokio::test]
    async fn auth_service_rejects_missing_credentials() {
        let db = crate::test_support::test_db().await;
        let ctx = context(db);
        let err = AuthService::authenticate(&ctx, &RequestContext::default())
            .await
            .expect_err("should reject");
        assert!(matches!(err, ServiceError::Unauthorized(_)));
    }

    #[tokio::test]
    async fn api_key_via_query_parameter() {
        let db = crate::test_support::test_db().await;
        seed_api_key(&db, "qtok", "QueryKey").await;

        let ctx = context(db);
        let request = RequestContext {
            query_string: Some("ApiKey=qtok&foo=bar".to_owned()),
            ..Default::default()
        };
        let info = ctx.get_authorization_info(&request).await.expect("info");
        assert!(info.is_authenticated);
        assert!(info.is_api_key);
        assert_eq!(info.client.as_deref(), Some("QueryKey"));
    }
}
