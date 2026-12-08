//! Request authentication — Jellyfin's `MediaBrowser` authorization scheme.
//!
//! Jellyfin clients present their access token in one of several places:
//!
//! - `Authorization: MediaBrowser Token="…", Client="…", Device="…",
//!   DeviceId="…", Version="…"`
//! - the `ApiKey` query parameter
//!
//! The Emby-era forms are honoured only while the server configuration's
//! `EnableLegacyAuthorization` is on (gated in `AuthorizationContext.cs`),
//! which Jellyfin 12 leaves off by default (`ServerConfiguration.cs`):
//!
//! - `X-Emby-Authorization` (same grammar as `Authorization`)
//! - `X-Emby-Token` / `X-MediaBrowser-Token` (bare token)
//! - the `api_key` query parameter
//! - the `Emby` scheme name in place of `MediaBrowser`
//!
//! Parsing lives in `ferrofin-core`'s `FerrofinAuthorizationContext`, behind
//! the `ferrofin_traits` `AuthorizationContext` seam. The session WebSocket
//! (`handlers::websocket`) authenticates through the same path.
//!
//! Two pieces mirror the C# `MediaBrowser.Controller.Net` layer:
//!
//! - [`auth_context_layer`] — a middleware that builds a transport-agnostic
//!   [`RequestContext`] from the request's credential headers + query, asks
//!   `AuthorizationContext` to parse it into an [`AuthorizationInfo`], and
//!   stashes that as a request extension. It never rejects: an anonymous request
//!   still gets a (default) [`AuthorizationInfo`], matching the C# behaviour
//!   where `[Authorize]` — not the context builder — enforces auth.
//! - [`RequireAuth`] — a `FromRequestParts` extractor for handlers behind
//!   `[Authorize]`. It runs `AuthService::authenticate`, yielding the
//!   authenticated [`AuthorizationInfo`] or a `401`.

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, Request, header};
use axum::middleware::Next;
use axum::response::Response;
use ferrofin_traits::net::RequestContext;
use ferrofin_traits::options::AuthorizationInfo;

use crate::error::ApiError;
use crate::state::AppState;

/// The headers [`AuthorizationContext`] reads: the two authorization headers
/// and the two bare-token ones (`GetAuthorizationDictionary` and
/// `GetAuthorizationInfoFromDictionary` in `AuthorizationContext.cs`).
///
/// [`auth_request_context`] copies no others, so a header the parser starts
/// reading has to be added here too.
static CREDENTIAL_HEADERS: [HeaderName; 4] = [
    header::AUTHORIZATION,
    HeaderName::from_static("x-emby-authorization"),
    HeaderName::from_static("x-emby-token"),
    HeaderName::from_static("x-mediabrowser-token"),
];

/// Builds the [`RequestContext`] authentication runs on: the
/// [`CREDENTIAL_HEADERS`], the raw query string for the `ApiKey`/`api_key`
/// parameter, and the caller's address.
///
/// This runs on every request, images and segments included, so it copies only
/// what the parser reads. A repeated header keeps its order, and a value is
/// read by [`header_text`]: one that is not UTF-8 is dropped.
pub(crate) fn auth_request_context(
    headers: &HeaderMap,
    query: Option<&str>,
    remote: Option<String>,
) -> RequestContext {
    // Not sized up front: an anonymous request, as an image fetch usually is,
    // then allocates nothing here.
    let mut copied = Vec::new();
    for name in &CREDENTIAL_HEADERS {
        copied.extend(headers.get_all(name).iter().filter_map(|value| {
            header_text(value).map(|v| (name.as_str().to_owned(), v.to_owned()))
        }));
    }
    RequestContext {
        headers: copied,
        query_string: query.map(ToOwned::to_owned),
        remote_endpoint: remote,
        scheme: None,
    }
}

/// A header value as Kestrel reads it: ASCII, else UTF-8 (a device name
/// such as `Salle de séjour`), where [`HeaderValue::to_str`] takes visible ASCII
/// only. The server edge refuses a value that is neither, as Kestrel does, so
/// `None` is only for a router served without it.
///
/// [`HeaderValue::to_str`]: axum::http::HeaderValue::to_str
pub(crate) fn header_text(value: &axum::http::HeaderValue) -> Option<&str> {
    std::str::from_utf8(value.as_bytes()).ok()
}

/// Builds a [`RequestContext`] from an axum request's headers and query string,
/// for what reads more of the request than authentication does: the `Host` a
/// system address is built from.
///
/// Copies every header as a `(name, value)` pair, read by [`header_text`] (a
/// value that is not UTF-8 is dropped), and carries the raw query string.
///
/// The scheme is left unresolved (`None`, read as `http`), and the `Host` is
/// the request's own. A context that builds addresses comes from
/// `handlers::system::context_from_parts`, which resolves the scheme and puts
/// a known proxy's `X-Forwarded-Host` in place of the `Host`.
pub(crate) fn request_context(
    headers: &HeaderMap,
    query: Option<&str>,
    remote: Option<String>,
) -> RequestContext {
    // Sized up front: `filter_map` reports a zero lower bound, so `collect` would
    // otherwise regrow this vector several times for every request that arrives.
    let mut copied = Vec::with_capacity(headers.len());
    copied.extend(headers.iter().filter_map(|(name, value)| {
        header_text(value).map(|v| (name.as_str().to_owned(), v.to_owned()))
    }));
    RequestContext {
        headers: copied,
        query_string: query.map(ToOwned::to_owned),
        remote_endpoint: remote,
        scheme: None,
    }
}

/// Middleware that resolves each request's [`AuthorizationInfo`] and stores it as
/// a request extension for downstream handlers and the [`RequireAuth`] extractor.
///
/// Mounted with [`axum::middleware::from_fn_with_state`]. It is non-rejecting:
/// a request that fails to parse still proceeds with a default
/// [`AuthorizationInfo`] (`is_authenticated == false`), so public routes keep
/// working and protected routes fail later in [`RequireAuth`].
///
/// # Errors
///
/// Never returns `Err`; the signature carries [`ApiError`] only so it composes
/// with the router's other fallible layers.
pub async fn auth_context_layer(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, ApiError> {
    let (mut parts, body) = request.into_parts();
    // C# `RequestHelpers.GetSession` re-logs session activity with
    // `httpContext.GetNormalizedRemoteIP().ToString()` on every request, so a
    // session's `RemoteEndPoint` tracks a roaming client. Without it every
    // session reports an empty address and every activity-log `ShortOverview`
    // built from it reads a bare "IP address: ".
    let remote = state.client_address(&parts).to_string();
    let ctx = auth_request_context(&parts.headers, parts.uri.query(), Some(remote));
    let info = state
        .auth_context()
        .get_authorization_info(&ctx)
        .await
        .unwrap_or_default();
    parts.extensions.insert(info);
    Ok(next.run(Request::from_parts(parts, body)).await)
}

/// Resolves credentials without applying a route's authorization policy.
async fn authenticated_info(
    parts: &mut Parts,
    state: &AppState,
) -> Result<AuthorizationInfo, ApiError> {
    if let Some(info) = parts
        .extensions
        .get::<AuthorizationInfo>()
        .filter(|info| info.is_authenticated)
    {
        return Ok(info.clone());
    }
    let ctx = auth_request_context(
        &parts.headers,
        parts.uri.query(),
        Some(state.client_address(parts).to_string()),
    );
    let info = state.auth_service().authenticate(&ctx).await?;
    if !info.is_authenticated {
        return Err(ApiError::Unauthorized("invalid credentials".to_owned()));
    }
    Ok(info)
}

/// Authenticated identity without a route authorization policy. Public routes
/// use `Result<AuthenticatedIdentity, ApiError>` to retain an optional caller
/// for visibility checks even when remote access or schedules deny other routes.
#[derive(Debug, Clone)]
pub struct AuthenticatedIdentity(pub AuthorizationInfo);
impl FromRequestParts<AppState> for AuthenticatedIdentity {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(authenticated_info(parts, state).await?))
    }
}

/// Applies DefaultAuthorizationHandler in upstream order. Production contexts
/// carry a shared policy from the token cache; alternate injected auth services
/// can resolve it through UserManager once here.
pub(crate) async fn default_authorization(
    mut info: AuthorizationInfo,
    parts: &Parts,
    state: &AppState,
    validate_schedule: bool,
) -> Result<AuthorizationInfo, ApiError> {
    if info.is_api_key {
        return Ok(info);
    }
    let client = state.client_address(parts);
    let policy = user_authorization(&info, client, state, validate_schedule).await?;
    info.user_policy = Some(policy);
    Ok(info)
}

/// The user half of [`default_authorization`], for a caller that holds the
/// [`AuthorizationInfo`] and has only to know the verdict: the user's policy
/// once it allows `client`, read from `info` when the token cache supplied it.
///
/// A stream route answers a request this way, so that one with no credential
/// stays anonymous while one naming a user is held to that user's account
/// (`handlers::streaming::require_streamable_item`).
pub(crate) async fn user_authorization(
    info: &AuthorizationInfo,
    client: std::net::IpAddr,
    state: &AppState,
    validate_schedule: bool,
) -> Result<std::sync::Arc<ferrofin_model::users::UserPolicy>, ApiError> {
    if info.user_id().is_nil() {
        return Err(ApiError::Forbidden("user identity required".to_owned()));
    }
    let policy = match (&info.user_policy, &info.user) {
        (Some(policy), _) => Some(std::sync::Arc::clone(policy)),
        (None, Some(user)) => crate::handlers::users::user_policy(state, user)
            .await?
            .map(std::sync::Arc::new),
        (None, None) => None,
    }
    .ok_or_else(|| ApiError::Forbidden("user policy required".to_owned()))?;
    if policy.is_disabled {
        return Err(ApiError::Unauthorized("account disabled".to_owned()));
    }
    if !state.is_in_local_network(client) && !policy.enable_remote_access {
        return Err(ApiError::Forbidden(
            "remote access is not permitted for this user".to_owned(),
        ));
    }
    if !policy.is_administrator
        && validate_schedule
        && !parental_schedule_allows(&policy.access_schedules, chrono::Local::now())
    {
        return Err(ApiError::Forbidden(
            "outside this user's access schedule".to_owned(),
        ));
    }
    Ok(policy)
}

/// Jellyfin's default policy: authenticated API key or user, with remote access
/// and the current access schedule checked on every request.
#[derive(Debug, Clone)]
pub struct RequireAuth(pub AuthorizationInfo);
impl FromRequestParts<AppState> for RequireAuth {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let info = authenticated_info(parts, state).await?;
        Ok(Self(default_authorization(info, parts, state, true).await?))
    }
}

/// Default authorization with the schedule exemption used by GetUserById.
/// Remote-access restrictions still apply.
#[derive(Debug, Clone)]
pub struct RequireAuthIgnoringSchedule(pub AuthorizationInfo);
impl FromRequestParts<AppState> for RequireAuthIgnoringSchedule {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let info = authenticated_info(parts, state).await?;
        Ok(Self(
            default_authorization(info, parts, state, false).await?,
        ))
    }
}

/// Elevation combined with a controller-level default policy, as on
/// ConfigurationController, ItemLookupController and the Intro Skipper
/// plugin's SkipIntroController writes. Unlike bare elevation,
/// these routes also enforce the user's remote-access restriction.
#[derive(Debug, Clone)]
pub struct RequireAdminWithDefault(pub AuthorizationInfo);
impl FromRequestParts<AppState> for RequireAdminWithDefault {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let RequireAdmin(info) = RequireAdmin::from_request_parts(parts, state).await?;
        Ok(Self(default_authorization(info, parts, state, true).await?))
    }
}

/// Extractor for handlers behind Jellyfin's `RequiresElevation` policy.
///
/// Port of `Policies.RequiresElevation`, which upstream declares on 74
/// controller actions: the caller must be an API key, or a user whose policy
/// grants `IsAdministrator`. Anything else is `403`.
///
/// This exists because several controllers carried a comment saying elevation
/// was "applied at the composition root's auth layer" — a layer that was never
/// built. The result was that every elevation-gated route was reachable by any
/// authenticated account: an ordinary user could `POST /Users/{ownId}/Policy`
/// with `IsAdministrator: true` and be an administrator in one request, or read
/// `GET /Devices` and harvest the administrator's plaintext access token. Gate
/// in the extractor, never in a comment.
///
/// An API key is elevated, matching C# — `Policies.RequiresElevation` is
/// satisfied by the `ApiKey` scheme without a user attached.
#[derive(Debug, Clone)]
pub struct RequireAdmin(pub AuthorizationInfo);

impl FromRequestParts<AppState> for RequireAdmin {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let info = authenticated_info(parts, state).await?;
        if is_administrator_identity(state, &info).await? {
            return Ok(Self(info));
        }
        Err(ApiError::Forbidden(
            "administrator access required".to_owned(),
        ))
    }
}

/// Whether an authenticated caller carries the `Administrator` role: an API
/// key (the `ApiKey` scheme's principal), or a user whose policy says so.
/// Public routes that only *prefer* administrators (`User.IsInRole`) use this
/// on their optional [`AuthenticatedIdentity`].
///
/// # Errors
///
/// A failed policy lookup.
pub async fn is_administrator_identity(
    state: &AppState,
    info: &AuthorizationInfo,
) -> Result<bool, ApiError> {
    if info.is_api_key {
        return Ok(true);
    }
    let Some(user) = &info.user else {
        return Ok(false);
    };
    match &info.user_policy {
        Some(policy) => Ok(policy.is_administrator),
        None => crate::handlers::users::is_administrator(state, user).await,
    }
}

/// Extractor for handlers behind Jellyfin's `LiveTvAccess` policy.
///
/// Port of `options.AddPolicy(Policies.LiveTvAccess, new
/// UserPermissionRequirement(PermissionKind.EnableLiveTvAccess))`
/// (v10.11.8 `ApiServiceCollectionExtensions.cs:80`). v10.11.8's
/// `LiveTvController` declares it on 22 read actions. Ferrofin served them under
/// plain [`RequireAuth`], so "Allow Live TV access" was a checkbox the dashboard
/// rendered and the server ignored — an account with it cleared could still
/// browse the whole guide.
///
/// The policy itself is `require_user_permission`, which both Live TV
/// extractors share; this one names `EnableLiveTvAccess` as the permission the
/// non-administrator arm demands. `EnableLiveTvAccess` defaults to `true`
/// (`UserEntityExtensions.cs:187`), which is why a stock account sees no change.
#[derive(Debug, Clone)]
pub struct RequireLiveTvAccess(pub AuthorizationInfo);

impl FromRequestParts<AppState> for RequireLiveTvAccess {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let (info, _) = require_user_permission(parts, state, |p| p.enable_live_tv_access).await?;
        Ok(Self(info))
    }
}

/// Extractor for handlers behind Jellyfin's `LiveTvManagement` policy.
///
/// Port of `options.AddPolicy(Policies.LiveTvManagement, new
/// UserPermissionRequirement(PermissionKind.EnableLiveTvManagement))`
/// (v10.11.8 `ApiServiceCollectionExtensions.cs:81`), declared on the
/// controller's seven timer/recording mutations. Ferrofin shipped most of them
/// under plain [`RequireAuth`] — any authenticated account could cancel a
/// timer — and the rest under [`RequireAdmin`], which refused the
/// non-administrator the dashboard had explicitly granted recording rights.
///
/// The policy itself is `require_user_permission`; this one names
/// `EnableLiveTvManagement`, which defaults to `false`
/// (`UserEntityExtensions.cs:188`).
#[derive(Debug, Clone)]
pub struct RequireLiveTvManagement(pub AuthorizationInfo);

impl FromRequestParts<AppState> for RequireLiveTvManagement {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let (info, _) =
            require_user_permission(parts, state, |p| p.enable_live_tv_management).await?;
        Ok(Self(info))
    }
}

/// Jellyfin's `SubtitleManagement` policy for upload, remote search/download
/// and remote subtitle retrieval. Deleting subtitles still requires elevation.
#[derive(Debug, Clone)]
pub struct RequireSubtitleManagement(pub AuthorizationInfo);

impl FromRequestParts<AppState> for RequireSubtitleManagement {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let (info, _) =
            require_user_permission(parts, state, |p| p.enable_subtitle_management).await?;
        Ok(Self(info))
    }
}

/// Enforces Jellyfin's `Download` policy before resolving or serving a file.
#[derive(Debug, Clone)]
pub struct RequireDownload(
    pub AuthorizationInfo,
    pub Option<ferrofin_model::users::UserPolicy>,
);

impl FromRequestParts<AppState> for RequireDownload {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let (info, policy) =
            require_user_permission(parts, state, |p| p.enable_content_downloading).await?;
        Ok(Self(info, policy))
    }
}

/// The shared body of the user permission extractors — a port of the
/// **whole** `UserPermissionRequirement` policy, which is two handlers deep.
///
/// Read alone, `UserPermissionHandler` (v10.11.8
/// `Jellyfin.Api/Auth/UserPermissionPolicy/UserPermissionHandler.cs`) is a bare
/// permission check: API key succeeds, otherwise `user.HasPermission(kind)`.
/// That is not the policy. `UserPermissionRequirement` **subclasses**
/// `DefaultAuthorizationRequirement` (`UserPermissionRequirement.cs:9`), and
/// `DefaultAuthorizationHandler` — registered as an `IAuthorizationHandler`
/// first, "so that it is evaluated first"
/// (`ApiServiceCollectionExtensions.cs:59`) — is an
/// `AuthorizationHandler<DefaultAuthorizationRequirement>`, whose base
/// `HandleAsync` dispatches over `context.Requirements.OfType<TRequirement>()`
/// and therefore matches every subclass. So `DefaultAuthorizationHandler` runs
/// against these permission policies as well, and its own closing comment says so:
/// "Only succeed if the requirement isn't a subclass as any subclassed
/// requirement will handle success in its own handler"
/// (`DefaultAuthorizationHandler.cs:86-90`).
///
/// The composed decision, in `DefaultAuthorizationHandler`'s order — the order
/// matters, because ASP.NET Core's `context.Fail()` is unconditional and beats
/// any `Succeed`, so an arm's *position* relative to the admin arm decides
/// whether an administrator escapes it:
///
/// 1. **API key → allow** (`:53-57`, and `UserPermissionHandler` agrees):
///    "Api keys are unrestricted."
/// 2. **Remote caller without `EnableRemoteAccess` → deny** (`:66-70`). Before
///    the admin arm, so it refuses a remote administrator too.
/// 3. **Administrator → allow** (`:73-77`): "Admins can do everything." This is
///    the arm the batch that added these extractors missed for `LiveTvAccess`.
///    It is not a lab artefact: it is why a real 10.11.8 served
///    `DELETE /LiveTv/Timers/{id}` and `POST /LiveTv/SeriesTimers` to an
///    administrator whose stored `EnableLiveTvManagement` was `0` (the shipped
///    default), and `POST /Collections` to the same caller under the unrelated
///    `CollectionManagement` policy with `EnableCollectionManagement = 0`.
///    Both measurements are of this one arm, and it is not per-policy: it
///    governs `LiveTvAccess` exactly as it governs `LiveTvManagement`.
/// 4. **Outside the parental/access schedule → deny** (`:81-84`).
///    `UserPermissionRequirement` leaves `validateParentalSchedule` at its
///    default `true` (`UserPermissionRequirement.cs:17`). After the admin arm,
///    so an administrator is not schedule-bound.
/// 5. **The named permission** — `DefaultAuthorizationHandler` deliberately does
///    *not* succeed a subclassed requirement (`:87-90`), leaving
///    `UserPermissionHandler` to allow only a holder of the permission.
///
/// Anything that reaches neither an allow arm nor a `Fail` is `403`: the
/// requirement is simply never satisfied.
async fn require_user_permission(
    parts: &mut Parts,
    state: &AppState,
    permission: fn(&ferrofin_model::users::UserPolicy) -> bool,
) -> Result<(AuthorizationInfo, Option<ferrofin_model::users::UserPolicy>), ApiError> {
    let RequireAuth(info) = RequireAuth::from_request_parts(parts, state).await?;
    if info.is_api_key {
        return Ok((info, None));
    }
    let policy = info
        .user_policy
        .as_deref()
        .cloned()
        .ok_or_else(|| ApiError::Forbidden("user permission required".to_owned()))?;
    if policy.is_administrator {
        return Ok((info, Some(policy)));
    }
    // 5. The permission the policy names.
    if permission(&policy) {
        return Ok((info, Some(policy)));
    }
    Err(ApiError::Forbidden("user permission required".to_owned()))
}

/// Whether `now` falls inside any of `schedules`, or there are none — C#
/// `UserEntityExtensions.IsParentalScheduleAllowed` (`:148-152`, `:210-220`).
///
/// C# evaluates `DateTime.UtcNow.ToLocalTime()`, i.e. server-local wall clock,
/// and compares `TimeOfDay.TotalHours` against the schedule's fractional
/// `StartHour`/`EndHour` inclusively at both ends. `ferrofin-core` already ports
/// this over the `AccessSchedules` table for the login path
/// (`user_entity_ext::is_parental_schedule_allowed`); this is the same rule over
/// the [`UserPolicy`](ferrofin_model::users::UserPolicy) projection of those
/// rows, because `ferrofin-api` may not depend on `ferrofin-core` and the policy
/// DTO already carries them.
fn parental_schedule_allows(
    schedules: &[ferrofin_model::users::AccessSchedule],
    now: chrono::DateTime<chrono::Local>,
) -> bool {
    use chrono::{Datelike as _, Timelike as _};

    if schedules.is_empty() {
        return true;
    }
    // TimeOfDay.TotalHours includes subsecond time: the first fraction of a
    // second after EndHour must not remain inside the allowed window.
    let hour = (f64::from(now.num_seconds_from_midnight())
        + f64::from(now.nanosecond()) / 1_000_000_000.0)
        / 3600.0;
    let weekday = now.date_naive().weekday();
    schedules.iter().any(|s| {
        day_of_week_contains(s.day_of_week, weekday) && hour >= s.start_hour && hour <= s.end_hour
    })
}

/// Whether a [`DynamicDayOfWeek`](ferrofin_model::users::DynamicDayOfWeek)
/// covers `weekday` — C# `DayOfWeekHelper.Contains` (`Jellyfin.Data/DayOfWeekHelper.cs:21-31`).
fn day_of_week_contains(
    day: ferrofin_model::users::DynamicDayOfWeek,
    weekday: chrono::Weekday,
) -> bool {
    use chrono::Weekday;
    use ferrofin_model::users::DynamicDayOfWeek as D;
    match day {
        D::Everyday => true,
        D::Weekday => !matches!(weekday, Weekday::Sat | Weekday::Sun),
        D::Weekend => matches!(weekday, Weekday::Sat | Weekday::Sun),
        D::Sunday => weekday == Weekday::Sun,
        D::Monday => weekday == Weekday::Mon,
        D::Tuesday => weekday == Weekday::Tue,
        D::Wednesday => weekday == Weekday::Wed,
        D::Thursday => weekday == Weekday::Thu,
        D::Friday => weekday == Weekday::Fri,
        D::Saturday => weekday == Weekday::Sat,
        D::Unrecognized(_) => false,
    }
}

/// Whether the setup window is closed, judged from a configuration read.
///
/// Fail-closed: if the configuration cannot be read, setup counts as complete,
/// so the anonymous setup routes stay shut rather than opening on an error.
fn startup_wizard_completed<E>(
    read: Result<std::sync::Arc<ferrofin_model::configuration::ServerConfiguration>, E>,
) -> bool {
    read.map_or(true, |c| c.is_startup_wizard_completed)
}

/// Extractor for handlers behind Jellyfin's `FirstTimeSetupOrDefault` policy.
///
/// Port of `FirstTimeSetupHandler`: while the startup wizard is **not** complete
/// (`!IsStartupWizardCompleted`), the endpoint is reachable anonymously — the
/// first-run web wizard hits e.g. `/Localization/Options` before any user exists.
/// Once setup is complete it behaves like [`RequireAuth`] (a valid token is
/// required, else `401`). The inner `Option` is `Some` when a token was validated,
/// `None` for an anonymous first-time-setup request.
#[derive(Debug, Clone)]
pub struct FirstTimeSetupOrAuth(pub Option<AuthorizationInfo>);

impl FromRequestParts<AppState> for FirstTimeSetupOrAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Wizard incomplete → allow anonymous (still surface a token if one is
        // present, but never reject). A config read error counts as complete.
        let wizard_complete = startup_wizard_completed(state.config.configuration().await);
        if !wizard_complete {
            let ctx = auth_request_context(&parts.headers, parts.uri.query(), None);
            let info = state.auth_service().authenticate(&ctx).await.ok();
            let info = match info {
                Some(info) if info.is_api_key || !info.user_id().is_nil() => {
                    Some(default_authorization(info, parts, state, false).await?)
                }
                other => other,
            };
            return Ok(Self(info));
        }
        let info = authenticated_info(parts, state).await?;
        Ok(Self(Some(
            default_authorization(info, parts, state, false).await?,
        )))
    }
}

/// Extractor for handlers behind Jellyfin's `FirstTimeSetupOrElevated` policy.
///
/// Port of `FirstTimeSetupHandler` with `RequireAdmin` set
/// (Jellyfin.Api/Auth/FirstTimeSetupPolicy/FirstTimeSetupHandler.cs:27-44):
/// while the startup wizard is **not** complete the endpoint is reachable
/// anonymously — the first-run web wizard has no account to authenticate with —
/// and once setup is complete it requires an ADMINISTRATOR, not merely a valid
/// token.
///
/// This is what gates the whole `StartupController` upstream
/// (`[Authorize(Policy = Policies.FirstTimeSetupOrElevated)]`,
/// StartupController.cs:18). Ungated, `POST /Startup/User` lets an anonymous
/// caller rename the first administrator and set its password on a fully
/// configured server.
#[derive(Debug, Clone)]
pub struct FirstTimeSetupOrElevated(pub Option<AuthorizationInfo>);

impl FromRequestParts<AppState> for FirstTimeSetupOrElevated {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // A config read error counts as complete, as in `FirstTimeSetupOrAuth`.
        let wizard_complete = startup_wizard_completed(state.config.configuration().await);
        if !wizard_complete {
            let ctx = auth_request_context(&parts.headers, parts.uri.query(), None);
            let info = state.auth_service().authenticate(&ctx).await.ok();
            let info = match info {
                Some(info) if info.is_api_key || !info.user_id().is_nil() => {
                    Some(default_authorization(info, parts, state, false).await?)
                }
                other => other,
            };
            return Ok(Self(info));
        }
        let RequireAdmin(info) = RequireAdmin::from_request_parts(parts, state).await?;
        Ok(Self(Some(
            default_authorization(info, parts, state, false).await?,
        )))
    }
}

/// Extractor for handlers behind Jellyfin's `LyricManagement` policy.
///
/// Port of `new UserPermissionRequirement(PermissionKind.EnableLyricManagement)`
/// (`ApiServiceCollectionExtensions.cs:88`, v10.11.8), which TWO handlers see:
///
/// 1. `UserPermissionHandler` — an API key has global permissions and succeeds
///    outright; otherwise the user must hold `EnableLyricManagement`, which
///    `UserEntityExtensions.AddDefaultPermissions` initialises to **false**.
/// 2. `DefaultAuthorizationHandler` — because `UserPermissionRequirement`
///    derives from `DefaultAuthorizationRequirement`, the default handler runs
///    for this requirement too, and its "Admins can do everything" branch
///    calls `context.Succeed(requirement)` before the permission is ever
///    consulted. So an administrator passes with the permission set to false.
///
/// That second leg is not a guess: measured on the lab pair, Jellyfin 10.11.8
/// accepts a lyric upload from the bench administrator whose
/// `Policy.EnableLyricManagement` reads `false`.
///
/// `LyricsController` puts the policy on five of its six actions; only
/// `GetLyrics` is a plain `[Authorize]`. Without it every authenticated
/// account could overwrite and delete any other user's lyrics — the same
/// "gated in a comment, not in code" hole [`RequireAdmin`] exists to close, and
/// invisible to a parity run whose bench user is an administrator.
///
/// The default handler's other two legs — refusing a remote caller without
/// `EnableRemoteAccess`, and the parental schedule (which administrators skip)
/// — run for this requirement too upstream, since `UserPermissionRequirement`
/// derives from `DefaultAuthorizationRequirement`. Here they come from
/// [`RequireAuth`], which this extractor runs before the permission check.
///
/// The policy itself is `require_user_permission`.
#[derive(Debug, Clone)]
pub struct RequireLyricManagement(pub AuthorizationInfo);

impl FromRequestParts<AppState> for RequireLyricManagement {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let (info, _) =
            require_user_permission(parts, state, |p| p.enable_lyric_management).await?;
        Ok(Self(info))
    }
}

/// Extractor for handlers behind Jellyfin's `CollectionManagement` policy,
/// which every `CollectionController` action declares.
///
/// Port of `new UserPermissionRequirement(PermissionKind.EnableCollectionManagement)`;
/// the policy itself is `require_user_permission`, whose administrator arm
/// is why an administrator with `EnableCollectionManagement = 0` may create
/// a collection on a real 10.11.8.
#[derive(Debug, Clone)]
pub struct RequireCollectionManagement(pub AuthorizationInfo);

impl FromRequestParts<AppState> for RequireCollectionManagement {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let (info, _) =
            require_user_permission(parts, state, |p| p.enable_collection_management).await?;
        Ok(Self(info))
    }
}

#[cfg(test)]
mod tests {
    use super::{auth_request_context, request_context, startup_wizard_completed};
    use axum::http::{HeaderMap, header};

    /// A configuration manager whose read always fails.
    struct UnreadableConfig;

    #[async_trait::async_trait]
    impl ferrofin_traits::configuration::ServerConfigurationManager for UnreadableConfig {
        fn application_paths(
            &self,
        ) -> std::sync::Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            std::sync::Arc::new(crate::test_support::FakePaths)
        }
        async fn configuration(
            &self,
        ) -> Result<
            std::sync::Arc<ferrofin_model::configuration::ServerConfiguration>,
            ferrofin_traits::error::ServiceError,
        > {
            Err(ferrofin_traits::error::ServiceError::backend("unreadable"))
        }
        async fn update_configuration(
            &self,
            _configuration: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            unimplemented!("not used")
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ferrofin_traits::error::ServiceError>
        {
            unimplemented!("not used")
        }
        async fn update_branding(
            &self,
            _branding: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            unimplemented!("not used")
        }
    }

    #[tokio::test]
    async fn both_setup_policies_refuse_anonymous_requests_when_the_configuration_is_unreadable() {
        use super::{FirstTimeSetupOrAuth, FirstTimeSetupOrElevated};
        use axum::extract::FromRequestParts as _;
        let state = crate::test_support::fake_state_with(
            std::sync::Arc::new(crate::test_support::FakeAuthService),
            std::sync::Arc::new(UnreadableConfig),
        );
        let parts = || {
            axum::http::Request::builder()
                .uri("/Startup/Configuration")
                .body(())
                .expect("request")
                .into_parts()
                .0
        };
        let or_auth = FirstTimeSetupOrAuth::from_request_parts(&mut parts(), &state).await;
        assert!(or_auth.is_err(), "FirstTimeSetupOrAuth must refuse");
        let or_elevated = FirstTimeSetupOrElevated::from_request_parts(&mut parts(), &state).await;
        assert!(or_elevated.is_err(), "FirstTimeSetupOrElevated must refuse");
    }

    #[test]
    fn setup_window_check_fails_closed_on_a_read_error() {
        use ferrofin_model::configuration::ServerConfiguration;
        use std::sync::Arc;
        assert!(startup_wizard_completed::<()>(Err(())));
        assert!(!startup_wizard_completed::<()>(Ok(Arc::new(
            ServerConfiguration::default()
        ))));
        let done = ServerConfiguration {
            is_startup_wizard_completed: true,
            ..ServerConfiguration::default()
        };
        assert!(startup_wizard_completed::<()>(Ok(Arc::new(done))));
    }

    #[test]
    fn access_schedule_preserves_fractional_second_boundaries() {
        use chrono::TimeZone as _;
        for (hour, minute, second, nanos, expected) in [
            (9, 29, 59, 999_999_900, false),
            (9, 30, 0, 0, true),
            (10, 30, 0, 0, true),
            (10, 30, 0, 100, false),
            (10, 30, 0, 500_000_000, false),
        ] {
            let local = chrono::NaiveDate::from_ymd_opt(2026, 10, 5)
                .unwrap()
                .and_hms_nano_opt(hour, minute, second, nanos)
                .unwrap();
            let now = chrono::Local.from_local_datetime(&local).single().unwrap();
            let schedule = ferrofin_model::users::AccessSchedule {
                day_of_week: ferrofin_model::users::DynamicDayOfWeek::Everyday,
                start_hour: 9.5,
                end_hour: 10.5,
                ..Default::default()
            };
            assert_eq!(
                super::parental_schedule_allows(&[schedule], now),
                expected,
                "{local}"
            );
        }
    }

    #[test]
    fn request_context_copies_headers_and_query() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Emby-Token", "abc123".parse().unwrap());
        let ctx = request_context(&headers, Some("api_key=xyz"), Some("1.2.3.4".to_owned()));
        assert_eq!(ctx.header("x-emby-token"), Some("abc123"));
        assert_eq!(ctx.query_string.as_deref(), Some("api_key=xyz"));
        assert_eq!(ctx.remote_endpoint.as_deref(), Some("1.2.3.4"));
    }

    #[test]
    fn request_context_skips_non_utf8_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Bytes",
            axum::http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        let ctx = request_context(&headers, None, None);
        assert!(ctx.header("x-bytes").is_none());
        assert_eq!(ctx.query_string, None);
    }

    /// A UTF-8 value outside ASCII is read, as Kestrel reads it: a client
    /// whose device name has an accent or a curly apostrophe signs in on
    /// Jellyfin 12.4 under that name.
    #[test]
    fn context_builders_keep_a_utf8_value() {
        let value = r#"MediaBrowser Client="probe", Device="Salle de séjour’s TV", DeviceId="d1", Version="1""#;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_bytes(value.as_bytes()).unwrap(),
        );
        for ctx in [
            auth_request_context(&headers, None, None),
            request_context(&headers, None, None),
        ] {
            assert_eq!(ctx.header("authorization"), Some(value));
        }
    }
}
