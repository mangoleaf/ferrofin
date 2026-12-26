//! `ConfigurationController` — server configuration read/write.
//!
//! Ports the `[Route("System")]` configuration actions:
//! - `GET`/`POST /System/Configuration` — the strongly-typed [`ServerConfiguration`].
//! - `GET /System/Configuration/MetadataOptions/Default` — a default [`MetadataOptions`].
//! - `POST /System/Configuration/Branding` — update the branding config.
//! - `GET`/`POST /System/Configuration/{key}` — a *named* configuration.
//!
//! Named configurations are Jellyfin's pluggable per-key config store, and a
//! key is one only while a store is registered under it: `branding`,
//! `encoding`, `network`, `metadata`, `xbmcmetadata`, `livetv` and `database`.
//! Any other key is not found on read (`404`) and fails on save (`500`), as
//! upstream. `branding` has a dedicated typed store; the others use per-key
//! files at `{config}/{key}.json`, as upstream's `{config}/{key}.xml`, except
//! `database`, which is SQLite and read-only. They bind through typed
//! JsonDefaults converters before persistence and return typed documents on
//! reads.
//!
//! Every route is `[Authorize]`. The writes and
//! `GET /System/Configuration/MetadataOptions/Default` are also
//! `RequiresElevation` and take [`RequireAdminWithDefault`] (administrator,
//! plus the default policy's user checks, remote access included); the other
//! reads take [`RequireAuth`].

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use ferrofin_model::branding::{BrandingOptions, BrandingOptionsDto};
use ferrofin_model::configuration::{MetadataOptions, ServerConfiguration};
use serde_json::Value;

use crate::auth::{RequireAdminWithDefault, RequireAuth, is_administrator_identity};
use crate::error::ApiError;
use crate::extract::{JsonBody, JsonValueBody, RequiredRouteString, RouteParameter};
use crate::handlers::branding::strip_login_buttons;
use crate::state::AppState;

/// The on-disk file backing a persisted named configuration, or `None` when
/// `key` is not one Ferrofin stores in a file.
///
/// `key` comes straight from the URL, so this is the path-traversal guard. The
/// file sits beside `system.json` in the configuration directory, so only the
/// registered stores' keys are allowed: `system`, `..` or a path would name
/// the server configuration or leave the directory.
pub(crate) fn named_config_file(state: &AppState, key: &str) -> Option<std::path::PathBuf> {
    let key = key.to_ascii_lowercase();
    // The stores `normalize_named_configuration` binds, less `database`, and
    // ferrofin-core's `named_configuration_files::FILES`: keep them in step.
    if ![
        "branding",
        "encoding",
        "network",
        "metadata",
        "xbmcmetadata",
        "livetv",
    ]
    .contains(&key.as_str())
    {
        return None;
    }
    let dir = state
        .config
        .application_paths()
        .configuration_directory_path();
    Some(std::path::Path::new(&dir).join(format!("{key}.json")))
}

/// `GET /System/Configuration` — the current server configuration.
///
/// Port of `ConfigurationController.GetConfiguration`, hardened to require
/// administrator elevation (`RequireAdminWithDefault`).
#[utoipa::path(
    get,
    path = "/System/Configuration",
    responses((status = 200, description = "Application configuration returned", body = ServerConfiguration)),
    tag = "ferrofin"
)]
async fn get_configuration(
    State(state): State<AppState>,
    _auth: RequireAdminWithDefault,
) -> Result<Json<ServerConfiguration>, ApiError> {
    // The seam hands out a shared handle; this endpoint owns its response body,
    // so it is one of the few callers that deep-clones the document.
    Ok(Json((*state.config.configuration().await?).clone()))
}

/// `POST /System/Configuration` — replace the server configuration.
///
/// Port of `ConfigurationController.UpdateConfiguration` (elevation-gated),
/// except that a stored `IsStartupWizardCompleted = true` is kept whatever the
/// body says (the core `commit`; an owner decision recorded in the parity row).
/// It saves on [`run_detached`]'s task, so a client that hangs up does not stop
/// the synchronous action's save.
///
/// [`run_detached`]: crate::handlers::run_detached
#[utoipa::path(
    post,
    path = "/System/Configuration",
    request_body = ServerConfiguration,
    responses((status = 204, description = "Configuration updated")),
    tag = "ferrofin"
)]
async fn update_configuration(
    State(state): State<AppState>,
    _auth: RequireAdminWithDefault,
    JsonBody(configuration): JsonBody<ServerConfiguration>,
) -> Result<StatusCode, ApiError> {
    crate::handlers::run_detached(async move {
        state.config.update_configuration(&configuration).await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /System/Configuration/MetadataOptions/Default` — a default [`MetadataOptions`].
///
/// Port of `ConfigurationController.GetDefaultMetadataOptions`; returns a fresh
/// `new MetadataOptions()` (all defaults).
#[utoipa::path(
    get,
    path = "/System/Configuration/MetadataOptions/Default",
    responses((status = 200, description = "Metadata options returned", body = MetadataOptions)),
    tag = "ferrofin"
)]
async fn get_default_metadata_options(_auth: RequireAdminWithDefault) -> Json<MetadataOptions> {
    Json(MetadataOptions::default())
}

/// `POST /System/Configuration/Branding` — update the branding configuration.
///
/// Port of `ConfigurationController.UpdateBrandingConfiguration`: reads the
/// current branding to preserve `SplashscreenLocation`, overlays the DTO's three
/// editable fields, and persists, on [`run_detached`]'s task, so a client that
/// hangs up does not stop the synchronous action's save. The Single Sign-On
/// sign-in buttons `GET /Branding/Configuration` served are dropped from the
/// disclaimer first ([`strip_login_buttons`]).
///
/// [`run_detached`]: crate::handlers::run_detached
#[utoipa::path(
    post,
    path = "/System/Configuration/Branding",
    request_body = BrandingOptionsDto,
    responses((status = 204, description = "Branding configuration updated")),
    tag = "ferrofin"
)]
async fn update_branding_configuration(
    State(state): State<AppState>,
    _auth: RequireAdminWithDefault,
    JsonBody(dto): JsonBody<BrandingOptionsDto>,
) -> Result<StatusCode, ApiError> {
    crate::handlers::run_detached(async move {
        let mut current = state.config.get_branding().await?;
        current.login_disclaimer = dto.login_disclaimer;
        strip_login_buttons(&mut current.login_disclaimer);
        current.custom_css = dto.custom_css;
        current.splashscreen_enabled = dto.splashscreen_enabled;
        state.config.update_branding(&current).await?;
        run_committed_checks(&state, "branding")
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `{key}`, the `[FromRoute, Required] string` of `GetNamedConfiguration` and
/// `UpdateNamedConfiguration`.
struct Key;

impl RouteParameter for Key {
    const NAME: &'static str = "key";
}

/// `GET /System/Configuration/{key}` — a named configuration.
///
/// Port of `ConfigurationController.GetNamedConfiguration`: the configuration
/// manager's `GetConfiguration(key)`
/// ([`ServerConfigurationManager::get_named_configuration`]), which binds the
/// stored document to its type, reads one that does not parse as its
/// defaults, and fails on one it cannot read. A key no store is registered
/// under is `404`, as `GetConfiguration`'s `ResourceNotFoundException` is.
/// Unless the caller is an administrator, every string, list and object member
/// of `livetv` and `network` not listed as open reads empty
/// ([`blank_for_non_administrator`]); `encoding`, which the player reads, stays
/// whole.
///
/// [`ServerConfigurationManager::get_named_configuration`]: ferrofin_traits::configuration::ServerConfigurationManager::get_named_configuration
#[utoipa::path(
    get,
    path = "/System/Configuration/{key}",
    params(("key" = String, Path, description = "Configuration key")),
    responses((status = 200, description = "Configuration returned")),
    tag = "ferrofin"
)]
async fn get_named_configuration(
    State(state): State<AppState>,
    auth: RequireAuth,
    RequiredRouteString(key, _): RequiredRouteString<Key>,
) -> Result<Json<Value>, ApiError> {
    // Typed here, not through the document: the numbers JsonDefaults cannot
    // write must answer 400, not come back as `null`.
    if key.eq_ignore_ascii_case("encoding") {
        return encoding_response(&state.config.get_encoding_options().await?).map(Json);
    }
    let Some(mut value) = state.config.get_named_configuration(&key).await? else {
        return Err(ApiError::NotFound(format!(
            "Configuration with key {key} not found."
        )));
    };
    // `livetv` merges the persisted scalars (recording paths, padding) with the
    // canonical tuner/provider rows the Live TV manager keeps in SQLite — the
    // dashboard's Live TV page renders its tuner and guide-provider lists from
    // this config object, so they must reflect the manager's state.
    if key.eq_ignore_ascii_case("livetv")
        && let (Some(live_tv), Value::Object(map)) = (state.live_tv.as_ref(), &mut value)
    {
        let to_value = |r: Result<Value, serde_json::Error>| {
            r.map_err(|e| {
                ApiError::from(ferrofin_traits::error::ServiceError::backend(format!(
                    "serialize configuration `{key}`: {e}"
                )))
            })
        };
        // A backend failure must not read as "no tuners configured": the
        // rows still render empty (Jellyfin's corrupt-store fallback also
        // yields an empty `LiveTvOptions`), but the failure is logged
        // instead of vanishing.
        let tuners = match live_tv.get_tuner_hosts().await {
            Ok(tuners) => tuners,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "listing Live TV tuner hosts failed; reporting none configured"
                );
                Vec::new()
            }
        };
        let providers = match live_tv.get_listing_providers().await {
            Ok(providers) => providers,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "listing Live TV listing providers failed; reporting none configured"
                );
                Vec::new()
            }
        };
        map.insert(
            "TunerHosts".to_owned(),
            to_value(serde_json::to_value(tuners))?,
        );
        map.insert(
            "ListingProviders".to_owned(),
            to_value(serde_json::to_value(providers))?,
        );
    }
    // Divergence (owner decision 2026-10-23, widened by gl-1093): upstream's
    // plain [Authorize] hands these credentials to every signed-in user, and
    // only the dashboard's admin pages read them. Blanked on the document
    // itself, so the lists a dashboard save left in `livetv.json` are covered
    // too. An administrator, who alone can save, reads every value.
    if !is_administrator_identity(&state, &auth.0).await? {
        blank_for_non_administrator(&key, &mut value);
    }
    Ok(Json(value))
}

/// The string and list members of a `livetv` document a caller who is not an
/// administrator reads. Left out: `RecordingPostProcessor` and its arguments, a command line
/// that can hold anything.
///
/// These lists say what is open, not what is secret, so a string, list or object
/// member a later port adds reads empty until someone decides otherwise here.
const OPEN_LIVE_TV_MEMBERS: &[&str] = &[
    "RecordingPath",
    "MovieRecordingPath",
    "SeriesRecordingPath",
    "TunerHosts",
    "ListingProviders",
    "MediaLocationsCreated",
];

/// The string members of a tuner row a caller who is not an administrator reads.
/// Left out: `Url`, which for an IPTV playlist usually carries the account's
/// user name and password, and `UserAgent`, which some providers check.
const OPEN_TUNER_HOST_MEMBERS: &[&str] = &["Id", "Type", "DeviceId", "FriendlyName", "Source"];

/// The string and list members of a listing provider row a caller who is not an
/// administrator reads. Left out: `Username`; `Password` (Schedules Direct
/// accepts the stored hash as the credential); `Path`, the XMLTV URL; `ZipCode`
/// and `ListingsId` (a Schedules Direct lineup id such as `USA-OTA-90210` holds
/// the ZIP code); `UserAgent`, as on a tuner; and `ChannelMappings`, keyed by
/// tuner channel id, which for an M3U channel hashes the tuner URL.
const OPEN_LISTING_PROVIDER_MEMBERS: &[&str] = &[
    "Id",
    "Type",
    "Country",
    "EnabledTuners",
    "NewsCategories",
    "SportsCategories",
    "KidsCategories",
    "MovieCategories",
    "MoviePrefix",
    "PreferredLanguage",
];

/// The string and list members of a `network` document a caller who is not an
/// administrator reads. Left out: `CertificatePassword`, the password `tls.rs` opens the
/// certificate with, and `CertificatePath`, the file it opens.
const OPEN_NETWORK_MEMBERS: &[&str] = &[
    "BaseUrl",
    "LocalNetworkSubnets",
    "LocalNetworkAddresses",
    "KnownProxies",
    "VirtualInterfaceNames",
    "PublishedServerUriBySubnet",
    "RemoteIPFilter",
];

/// Blanks what a caller who is not an administrator may not read of the
/// document `key` names: of `livetv` and each of its rows, and of `network`. The
/// other stores hold no credential.
fn blank_for_non_administrator(key: &str, document: &mut Value) {
    if key.eq_ignore_ascii_case("network") {
        blank_unlisted(document, OPEN_NETWORK_MEMBERS);
    } else if key.eq_ignore_ascii_case("livetv") {
        blank_unlisted(document, OPEN_LIVE_TV_MEMBERS);
        for (list, open) in [
            ("TunerHosts", OPEN_TUNER_HOST_MEMBERS),
            ("ListingProviders", OPEN_LISTING_PROVIDER_MEMBERS),
        ] {
            if let Some(Value::Array(rows)) = document.get_mut(list) {
                for row in rows {
                    blank_unlisted(row, open);
                }
            }
        }
    }
}

/// Empties every string, list and object member of `object` that `open` does
/// not name. The whole value goes, because an Xtream URL carries the account in
/// its path as well as its query. The member stays, with its type, because
/// clients decode these documents into fields that may not be null or missing.
/// A number or a flag holds no text to hide, and a member the document does not
/// have stays absent.
fn blank_unlisted(object: &mut Value, open: &[&str]) {
    let Value::Object(members) = object else {
        return;
    };
    for (name, value) in members {
        if open.contains(&name.as_str()) {
            continue;
        }
        match value {
            Value::String(text) => text.clear(),
            Value::Array(items) => items.clear(),
            Value::Object(fields) => fields.clear(),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
}

/// A JsonException thrown inside UpdateNamedConfiguration reaches Jellyfin's
/// exception middleware as 500; MVC syntax errors are still rejected as 400
/// before the controller runs.
fn configuration_error(error: &serde_json::Error) -> ApiError {
    ferrofin_traits::error::ServiceError::backend(format!("invalid named configuration: {error}"))
        .into()
}

// JsonDefaults reads named floating-point literals but cannot write them.
// Jellyfin persists these in XML; its response serialization throws an
// ArgumentException, which the exception middleware maps to HTTP 400.
fn encoding_response(
    options: &ferrofin_model::configuration::EncodingOptions,
) -> Result<Value, ApiError> {
    if [
        options.down_mix_audio_boost,
        options.tonemapping_desat,
        options.tonemapping_peak,
        options.tonemapping_param,
        options.vpp_tonemapping_brightness,
        options.vpp_tonemapping_contrast,
    ]
    .iter()
    .any(|value| !value.is_finite())
    {
        return Err(ApiError::BadRequest(
            "Non-finite numbers cannot be written as JSON.".into(),
        ));
    }
    serde_json::to_value(options).map_err(|error| configuration_error(&error))
}

fn normalize_named_configuration(key: &str, raw: &str) -> Result<Value, ApiError> {
    fn typed<T: serde::de::DeserializeOwned + serde::Serialize>(
        raw: &str,
    ) -> Result<Value, ApiError> {
        let config: T = crate::extract::deserialize_defaults(raw)
            .map_err(|error| configuration_error(&error))?;
        serde_json::to_value(config).map_err(|error| configuration_error(&error))
    }
    use ferrofin_model::configuration::{
        EncodingOptions, MetadataConfiguration, XbmcMetadataOptions,
    };
    match key.to_ascii_lowercase().as_str() {
        "branding" => typed::<BrandingOptions>(raw),
        "encoding" => typed::<EncodingOptions>(raw),
        "network" => typed::<ferrofin_networking::NetworkConfiguration>(raw),
        "metadata" => typed::<MetadataConfiguration>(raw),
        "xbmcmetadata" => typed::<XbmcMetadataOptions>(raw),
        "livetv" => typed::<ferrofin_model::live_tv::LiveTvOptions>(raw),
        // Jellyfin's `database` store picks the database provider for the next
        // start. Ferrofin runs on SQLite only, so a saved choice could never be
        // honoured; refuse it rather than keep a setting that does nothing.
        "database" => Err(ApiError::BadRequest(
            "Ferrofin runs on SQLite only, so the database configuration cannot be changed."
                .to_owned(),
        )),
        // `GetConfigurationType` looks the store up with `First()`, which throws
        // `InvalidOperationException` for a key none is registered under; the
        // exception middleware answers that 500.
        _ => Err(ferrofin_traits::error::ServiceError::backend(format!(
            "no configuration store is registered under the key {key}"
        ))
        .into()),
    }
}

/// `POST /System/Configuration/{key}` — update a named configuration.
///
/// Port of `ConfigurationController.UpdateNamedConfiguration` (elevation-gated).
/// Registered keys bind through their configuration DTO with exact member
/// names and JsonDefaults value conversion before being saved. `database` is
/// refused (`400`), and a key no store is registered under fails (`500`), as
/// upstream's store lookup does.
#[utoipa::path(
    post,
    path = "/System/Configuration/{key}",
    params(("key" = String, Path, description = "Configuration key")),
    request_body = Object,
    responses((status = 204, description = "Named configuration updated")),
    tag = "ferrofin"
)]
async fn update_named_configuration(
    State(state): State<AppState>,
    _auth: RequireAdminWithDefault,
    RequiredRouteString(key, _): RequiredRouteString<Key>,
    JsonValueBody(raw): JsonValueBody<Box<serde_json::value::RawValue>>,
) -> Result<StatusCode, ApiError> {
    let body = normalize_named_configuration(&key, raw.get())?;
    if key.eq_ignore_ascii_case("branding") {
        let mut branding: BrandingOptions =
            serde_json::from_value(body).map_err(|error| configuration_error(&error))?;
        // jellyfin-web's branding page saves here what it was served.
        strip_login_buttons(&mut branding.login_disclaimer);
        // A synchronous action upstream: a hang-up does not stop the save.
        crate::handlers::run_detached(async move {
            state.config.update_branding(&branding).await?;
            run_committed_checks(&state, &key)
        })
        .await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    // Once accepted, finish persistence and the live update even if the HTTP
    // client disconnects. The worker owns the save lock until both are done.
    crate::handlers::run_detached(save_named_configuration(state, key, body)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `BaseConfigurationManager.SaveConfiguration(key, …)` for a store the API
/// writes: validation, the atomic write under the save lock, the live network
/// policy for `network`, the configuration listeners, then the committed
/// checks. `body` is the document as it is saved.
pub(crate) async fn save_named_configuration(
    state: AppState,
    key: String,
    body: Value,
) -> Result<(), ApiError> {
    use ferrofin_traits::error::ServiceError;
    let path = named_config_file(&state, &key)
        .ok_or_else(|| ApiError::BadRequest("invalid configuration key".to_owned()))?;
    let save = state.configuration_write_lock.lock().await;
    // Parse everything needed by the live consumer before replacing the file.
    let network = if key.eq_ignore_ascii_case("network") {
        Some(
            serde_json::from_value::<ferrofin_networking::NetworkConfiguration>(body.clone())
                .map_err(|error| configuration_error(&error))?,
        )
    } else {
        None
    };
    let json = serde_json::to_string_pretty(&body).map_err(|error| configuration_error(&error))?;
    if let Some(validator) = state
        .configuration_validators
        .get(&key.to_ascii_lowercase())
    {
        // Validate against the document GET serves, as `SaveConfiguration`
        // passes `GetConfiguration(key)`: a malformed old document reads as its
        // defaults, so it stays repairable.
        let old = state
            .config
            .get_named_configuration(&key)
            .await?
            .unwrap_or_else(|| serde_json::json!({}));
        let old = serde_json::to_string(&old).map_err(|error| configuration_error(&error))?;
        validator.validate(&old, &json).map_err(validation_error)?;
    }
    let committed: std::sync::Arc<str> = json.clone().into();
    tokio::task::spawn_blocking(move || {
        ferrofin_util::file_helper::atomic_write(&path, json.as_bytes())
    })
    .await
    .map_err(|error| ServiceError::backend(format!("configuration writer: {error}")))?
    .map_err(|error| ServiceError::backend(format!("persist configuration `{key}`: {error}")))?;
    if let Some(config) = network {
        state.update_network_settings(&config).await;
    }
    state.config.named_configuration_updated(&key, committed);
    let checked = run_committed_checks(&state, &key);
    // `RecordingsManager.OnNamedConfigurationUpdated`, whatever the checks
    // answered. It saves `livetv` itself, so the lock goes first.
    drop(save);
    if key.eq_ignore_ascii_case("livetv")
        && let Some(live_tv) = state.live_tv.as_ref()
    {
        live_tv.create_recording_folders().await;
    }
    checked
}

/// Runs the checks registered for after a named save (Jellyfin's
/// `NamedConfigurationUpdated` handlers). An error answers the save, which
/// stays committed.
pub(crate) fn run_committed_checks(state: &AppState, key: &str) -> Result<(), ApiError> {
    for check in &state.committed_configuration_checks {
        check.check(key).map_err(validation_error)?;
    }
    Ok(())
}

/// A rejected or failed save as Jellyfin's exception middleware answers it:
/// a missing directory or file is `404`, anything else `500`.
fn validation_error(
    error: ferrofin_common::configuration::ConfigurationValidationError,
) -> ferrofin_traits::error::ServiceError {
    use ferrofin_common::configuration::ConfigurationValidationError;
    use ferrofin_traits::error::ServiceError;
    match error {
        ConfigurationValidationError::DirectoryNotFound(message)
        | ConfigurationValidationError::FileNotFound(message) => ServiceError::not_found(message),
        ConfigurationValidationError::InvalidOperation(message) => ServiceError::backend(message),
    }
}

/// `GET /System/Configuration/Branding` — the branding configuration.
///
/// Jellyfin serves branding through `GET /System/Configuration/{key}` (key
/// `branding`), but our static `POST /System/Configuration/Branding` route shadows
/// that exact path for *every* method — axum resolves the path first, then the
/// method, so a GET here 405s without a handler while ASP.NET's method-aware routing
/// falls through to the `{key}` action. Serving the same branding object here
/// restores the Jellyfin behavior (a client's `GET .../branding` returns 200).
async fn get_branding_configuration(
    State(state): State<AppState>,
    _auth: RequireAuth,
) -> Result<Json<Value>, ApiError> {
    serde_json::to_value(state.config.get_branding().await?)
        .map(Json)
        .map_err(|e| {
            ApiError::from(ferrofin_traits::error::ServiceError::backend(format!(
                "serialize branding configuration: {e}"
            )))
        })
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/System/Configuration",
            get(get_configuration).post(update_configuration),
        )
        .route(
            "/System/Configuration/MetadataOptions/Default",
            get(get_default_metadata_options),
        )
        .route(
            "/System/Configuration/Branding",
            get(get_branding_configuration).post(update_branding_configuration),
        )
        .route(
            "/System/Configuration/{key}",
            get(get_named_configuration).post(update_named_configuration),
        )
}

#[cfg(test)]
mod tests {
    use super::named_config_file;

    /// gl-319: the named documents sit beside `system.json`, so only the
    /// stores Ferrofin writes to a file have one.
    #[test]
    fn only_a_stored_named_configuration_has_a_file() {
        let state = crate::test_support::fake_state();
        for key in [
            "system",
            "System",
            "..",
            "../system",
            "users",
            "named",
            "database",
            "plugin-owned",
            "",
        ] {
            assert_eq!(named_config_file(&state, key), None, "{key:?}");
        }
        for key in [
            "branding",
            "encoding",
            "network",
            "metadata",
            "xbmcmetadata",
            "livetv",
        ] {
            let file = named_config_file(&state, &key.to_ascii_uppercase()).expect(key);
            let expected = format!("{key}.json");
            assert_eq!(
                file.file_name(),
                Some(std::ffi::OsStr::new(&expected)),
                "{key}"
            );
        }
    }
}
