//! `PluginsController` + `PackageController` — the Tier-1 plugin-manager surface.
//!
//! Ports the plugin/package/repository API over the
//! [`PluginManager`](ferrofin_traits::plugins::PluginManager) seam
//! (`AppState::plugins`), backed by the registry of compile-time plugins the
//! composition root registers (see `docs/PLUGINS_UPSTREAM.md`) plus the WASM
//! plugins staged in `{data_dir}/plugins`. Installing from a configured
//! repository and uninstalling a staged WASM plugin are real (restart-required
//! activation, Jellyfin's model); only uninstalling a *compiled-in* plugin is
//! rejected. Every mutating route (install/uninstall/repository-set/cancel/
//! enable/disable/configuration-write) requires an administrator, porting
//! Jellyfin's `RequiresElevation` policy; a WASM plugin's config JSON is
//! handed straight to the guest, so config writes are guest input. So do the
//! READS: `PluginsController` carries `[Authorize(Policy =
//! Policies.RequiresElevation)]` at CLASS level (v10.11.8
//! Jellyfin.Api/Controllers/PluginsController.cs:25, byte-identical on master)
//! with exactly one `[AllowAnonymous]` override, `GetPluginImage` (:221). A
//! plugin's configuration holds its credentials — Ferrofin used to hand
//! `{"ApiKey":…,"Username":…,"Password":…}` to any authenticated account,
//! guest profiles included.
//!
//! - `GET /Plugins` — installed plugins
//! - `GET|POST /Plugins/{id}/Configuration` — read/write a plugin's config
//!   JSON (write admin)
//! - `POST /Plugins/{id}/{version}/{Enable,Disable}` — toggle a plugin (admin)
//! - `DELETE /Plugins/{id}` / `/Plugins/{id}/{version}` — uninstall (admin;
//!   removes a staged WASM plugin, rejects a compiled-in one)
//! - `GET /Plugins/{id}/{version}/Image` — a plugin's bundled image
//! - `POST /Plugins/{id}/Manifest` — a plugin's manifest (read; `GetPluginManifest`)
//! - `GET /Repositories`, `POST /Repositories` — package-repository list (POST admin)
//! - `GET /Packages`, `GET /Packages/{name}` — the aggregated repository catalog
//! - `POST /Packages/Installed/{name}` — install from a repository (admin)
//! - `DELETE /Packages/Installing/{packageId}` — cancel a running install (admin)

use axum::body::Bytes;
use axum::extract::{FromRequest as _, Request, State};
use axum::handler::Handler as _;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ferrofin_model::plugins::{PluginInfo, PluginManifest, PluginStatus};
use ferrofin_model::updates::{PackageInfo, RepositoryInfo};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::{PluginDescriptor, PluginImageSource};
use uuid::Uuid;

use crate::auth::RequireAdmin;
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{
    DotnetGuid, JsonSeqBody, Path, ProblemDetails, Query, RequiredRouteString, RouteParameter,
    blank_route_values, upload_body_limit,
};
use crate::handlers::streaming::serve_static_file_without_ranges;
use crate::state::AppState;

/// Ports Jellyfin's `RequiresElevation` policy for the plugin-mutating
/// endpoints: an API key, or a user whose policy grants `IsAdministrator`.
///
/// Without this gate, any authenticated account (a guest profile, a stolen
/// playback token) could stage arbitrary code for the next boot.
///
/// Deliberate: this controller gates **in-handler**. Its elevated routes take
/// [`RequireAdmin`], and the eight elevated `PluginsController` routes and the
/// mutating package routes call this check too (the read-only package routes rely on
/// the extractor, as other admin controllers do) — staging executable code is
/// not mutating metadata, and the gate must hold even if a route's extractor
/// changes.
/// Don't drop it for consistency.
///
/// The extractor is [`RequireAdmin`], not [`RequireAuth`](crate::auth::RequireAuth):
/// a bare `RequiresElevation` runs no `DefaultAuthorizationRequirement`, so an
/// administrator whose policy has remote access off is still served from a
/// remote address (v12.4 `ApiServiceCollectionExtensions.cs:86-89`).
async fn require_admin(
    state: &AppState,
    auth: &ferrofin_traits::options::AuthorizationInfo,
) -> Result<(), ApiError> {
    if auth.is_api_key {
        return Ok(());
    }
    if let Some(user) = &auth.user
        && super::users::is_administrator(state, user).await?
    {
        return Ok(());
    }
    Err(ApiError::Denied("administrator access required"))
}

/// Parses a .NET `Version` into its four components, `-1` for any the string
/// omitted — the shape `System.Version` itself holds.
///
/// Every versioned plugin route binds `[FromRoute, Required] Version version`,
/// so the framework parses before the action runs: a string that is not a
/// `Version` is a model-binding failure (`400`), never a lookup miss. `Version`
/// accepts **two to four** dot-separated non-negative `Int32`s, each read as
/// `NumberStyles.Integer` (ASCII white space around it and a leading sign
/// bind), so `"10"` and `"notaversion"` both fail here exactly as they do
/// upstream, and an absent component is `-1` — which is why a live 10.11.8
/// answers 404 for `10.11.8` against an installed `10.11.8.0` (v10.11.8
/// Emby.Server.Implementations/Plugins/PluginManager.cs:293-311).
fn parse_dotnet_version(raw: &str) -> Option<[i64; 4]> {
    let parts: Vec<&str> = raw.split('.').collect();
    if !(2..=4).contains(&parts.len()) {
        return None;
    }
    let mut out = [-1i64; 4];
    for (slot, part) in out.iter_mut().zip(parts) {
        // `i64::from_str` takes the sign; `NumberStyles` white space is ASCII only.
        let value: i64 = part
            .trim_matches(|c| matches!(c, '\t'..='\r' | ' '))
            .parse()
            .ok()?;
        if value < 0 || value > i64::from(i32::MAX) {
            return None;
        }
        *slot = value;
    }
    Some(out)
}

/// Binds a versioned route's `[FromRoute, Required] Version version` and
/// checks it addresses the installed plugin, porting `IPluginManager.GetPlugin(id,
/// version)`. Returns `Some(response)` when the binder refuses the version,
/// the model-state `400` it answers before the action (a blank version is
/// `[Required]`'s, one that is no `Version` [`not_a_version`]); a miss is `404`.
///
/// `GetPlugin` with a version is
/// `_plugins.FirstOrDefault(p => p.Id.Equals(id) && p.Version.Equals(version))`
/// (v10.11.8 `PluginManager.cs:300-310`), and `Version.Equals` compares **all
/// four** components — so `10.11.8` does not match an installed `10.11.8.0`.
/// Ferrofin ignored the path version entirely, which made every versioned route
/// succeed for any version a client cared to send. Measured on the lane-3 lab
/// pair against Jellyfin 10.11.8, `DELETE /Plugins/{omdb}/{version}`:
/// `10.11.8.0` -> 204 on both; `9.9.9.9` -> J 404 / F 204; `10.11.8` -> J 404 /
/// F 204; `notaversion` -> J 400 / F 204.
///
/// A WASM plugin's version is semver (`0.2.0-beta.1`, `1.0.0+git.abc`), which
/// no .NET `Version` can hold, and jellyfin-web sends it back verbatim. So a
/// path version that is not a `Version` still addresses the plugin whose
/// stored version is exactly that string; any other one stays the binder's
/// `400`. Upstream manifests are always a `Version`, so no Jellyfin-reachable
/// request changes answer.
async fn version_rejection(
    state: &AppState,
    plugin_id: Uuid,
    version: &str,
) -> Result<Option<Response>, ApiError> {
    if let Some(rejection) = blank_route_values([("version", version)]) {
        return Ok(Some(rejection));
    }
    let Some(requested) = parse_dotnet_version(version) else {
        return match state.plugins.get_plugin(plugin_id).await? {
            Some(descriptor) if descriptor.version == version => Ok(None),
            _ => Ok(Some(not_a_version(version))),
        };
    };
    let not_found = || ApiError::Problem(ProblemStatus::NotFound);
    let descriptor = state
        .plugins
        .get_plugin(plugin_id)
        .await?
        .ok_or_else(not_found)?;
    // A stored version that is not a `Version` can never equal one, so it is a
    // miss rather than a server error — the same answer upstream gives.
    if parse_dotnet_version(&descriptor.version) != Some(requested) {
        return Err(not_found());
    }
    Ok(None)
}

/// The model-state `400` for a `{version}` that is no `Version`: the binder's
/// own wording for `VersionConverter`'s failure, keyed `version`.
fn not_a_version(version: &str) -> Response {
    crate::query::invalid_value("version", version).into_response()
}

/// A plugin manager's refusal: `NotFound()` for an unknown plugin or package,
/// and for one of Ferrofin's own (a compiled-in extension, a download that
/// fails its checksum) the reason.
fn refused(error: ServiceError) -> ApiError {
    match error {
        ServiceError::NotFound(_) => ApiError::Problem(ProblemStatus::NotFound),
        error => ApiError::with_message(error),
    }
}

/// Projects a manager [`PluginDescriptor`] into the `PluginInfo` wire DTO.
///
/// `LocalPlugin.GetPluginInfo`'s status: `Restart` while `restart_required`
/// (an enable turned the plugin on since the start), else [`saved_status`].
/// TODO(gl-729): report `Restart` for a plugin whose update is staged and
/// `Malfunctioned` for a WASM plugin the loader skipped, as upstream's
/// `PluginManager` does.
fn to_plugin_info(d: PluginDescriptor, restart_required: bool) -> PluginInfo {
    let status = if restart_required {
        PluginStatus::Restart
    } else {
        saved_status(&d)
    };
    PluginInfo {
        name: d.name,
        version: d.version,
        configuration_file_name: d.configuration_file_name,
        description: d.description,
        id: d.id,
        can_uninstall: d.can_uninstall,
        has_image: d.has_image,
        status,
    }
}

/// The status upstream keeps in the plugin's manifest (`Manifest.Status`). One
/// value, so a disable replaces `NotSupported`.
fn saved_status(d: &PluginDescriptor) -> PluginStatus {
    if !d.enabled {
        PluginStatus::Disabled
    } else if d.not_supported {
        PluginStatus::NotSupported
    } else {
        PluginStatus::Active
    }
}

/// `GET /Plugins` — list the installed plugins.
#[utoipa::path(
    get,
    path = "/Plugins",
    responses(
        (status = 200, description = "Installed plugins returned", body = [PluginInfo]),
        (status = 403, description = "Administrator access required")
    ),
    tag = "ferrofin"
)]
async fn get_plugins(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
) -> Result<Json<Vec<PluginInfo>>, ApiError> {
    require_admin(&state, &auth).await?;
    let mut plugins = state.plugins.list_plugins().await?;
    // `PluginsController.GetPlugins` is `_pluginManager.Plugins.OrderBy(p => p.Name)`
    // (v12.4 PluginsController.cs:56-58). Registration order is not the wire
    // order: a stock Jellyfin answers AudioDB, MusicBrainz, OMDb, Studio Images,
    // TMDb for the same five plugins Ferrofin registers TMDb-first, and the
    // dashboard renders the list in the order it arrives. `OrderBy` compares
    // with `string.CompareTo`, in the request's culture, not bytewise.
    let comparer =
        ferrofin_util::current_culture::comparer(&ferrofin_util::current_culture::capture()).ok();
    plugins.sort_by(|a, b| {
        comparer
            .as_ref()
            .map_or_else(|| a.name.cmp(&b.name), |c| c.compare(&a.name, &b.name))
    });
    Ok(Json(
        plugins
            .into_iter()
            .map(|d| {
                let restart_required = state.plugins.restart_required(d.id);
                to_plugin_info(d, restart_required)
            })
            .collect(),
    ))
}

/// `GET /Plugins/{pluginId}/Configuration` — a plugin's stored configuration.
///
/// Returns the plugin's config JSON (its defaults until set), without the null
/// properties upstream's serializer leaves out ([`without_nulls`]); `404` when
/// the plugin is not installed.
#[utoipa::path(
    get,
    path = "/Plugins/{pluginId}/Configuration",
    params(("pluginId" = String, Path, description = "Plugin id")),
    responses(
        (status = 200, description = "Configuration returned"),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "Plugin not found")
    ),
    tag = "ferrofin"
)]
async fn get_plugin_configuration(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(plugin_id)): Path<DotnetGuid>,
) -> Result<Response, ApiError> {
    // A plugin's configuration is where its credentials live; the C# gates this
    // read at class level (PluginsController.cs:25).
    require_admin(&state, &auth).await?;
    let bytes = state
        .plugins
        .get_plugin_configuration(plugin_id)
        .await
        .map_err(refused)?;
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        without_nulls(bytes),
    )
        .into_response())
}

/// The configuration as upstream's serializer writes it: `JsonDefaults` uses
/// `JsonIgnoreCondition.WhenWritingNull`, so an unset property (TMDb's
/// `string? PosterSize`, say) is left out rather than written as `null`. Array
/// elements are kept. A document with no null property, or that is not JSON, is
/// returned byte for byte, its key order included.
fn without_nulls(bytes: Vec<u8>) -> Vec<u8> {
    /// Removes the null properties under `value`; whether it removed any.
    fn strip(value: &mut serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(members) => {
                let before = members.len();
                members.retain(|_, member| !member.is_null());
                // `|=`, not `any`: every member is stripped, not just the first.
                let mut removed = members.len() != before;
                for member in members.values_mut() {
                    removed |= strip(member);
                }
                removed
            }
            serde_json::Value::Array(elements) => {
                let mut removed = false;
                for element in elements {
                    removed |= strip(element);
                }
                removed
            }
            _ => false,
        }
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return bytes;
    };
    if !strip(&mut value) {
        return bytes;
    }
    serde_json::to_vec(&value).unwrap_or(bytes)
}

/// `POST /Plugins/{pluginId}/Configuration` — replace a plugin's configuration.
///
/// The body is the plugin's opaque config object (validated as JSON). `404` when
/// the plugin is not installed, `400` when the body is not valid JSON, `413`
/// past `MAX_UPLOAD_BODY_BYTES`.
#[utoipa::path(
    post,
    path = "/Plugins/{pluginId}/Configuration",
    params(("pluginId" = String, Path, description = "Plugin id")),
    request_body = String,
    responses(
        (status = 204, description = "Configuration updated"),
        (status = 400, description = "Body is not valid JSON"),
        (status = 404, description = "Plugin not found"),
        (status = 413, description = "Body larger than 30,000,000 bytes")
    ),
    tag = "ferrofin"
)]
async fn update_plugin_configuration(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(plugin_id)): Path<DotnetGuid>,
    request: Request,
) -> Result<Response, ApiError> {
    require_admin(&state, &auth).await?;
    // `GetPlugin(pluginId)` answers its 404 before `Request.Body` is read, so
    // an unknown plugin is a 404 whatever the body's size.
    if state.plugins.get_plugin(plugin_id).await?.is_none() {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    }
    // The route's `upload_body_limit` sets the cap this read applies, and a
    // body past it is the read's own `413` rejection.
    let body = match Bytes::from_request(request, &state).await {
        Ok(body) => body,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    state
        .plugins
        .set_plugin_configuration(plugin_id, body.to_vec())
        .await
        .map_err(refused)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /Plugins/{pluginId}/{version}/Enable` — enable a plugin.
#[utoipa::path(
    post,
    path = "/Plugins/{pluginId}/{version}/Enable",
    params(
        ("pluginId" = String, Path, description = "Plugin id"),
        ("version" = String, Path, description = "Plugin version")
    ),
    responses(
        (status = 204, description = "Plugin enabled"),
        (status = 400, description = "Version is not a valid version string"),
        (status = 404, description = "Plugin or version not found")
    ),
    tag = "ferrofin"
)]
async fn enable_plugin(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(plugin_id), version)): Path<(DotnetGuid, String)>,
) -> Result<Response, ApiError> {
    require_admin(&state, &auth).await?;
    if let Some(rejection) = version_rejection(&state, plugin_id, &version).await? {
        return Ok(rejection);
    }
    state
        .plugins
        .enable_plugin(plugin_id)
        .await
        .map_err(refused)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /Plugins/{pluginId}/{version}/Disable` — disable a plugin.
#[utoipa::path(
    post,
    path = "/Plugins/{pluginId}/{version}/Disable",
    params(
        ("pluginId" = String, Path, description = "Plugin id"),
        ("version" = String, Path, description = "Plugin version")
    ),
    responses(
        (status = 204, description = "Plugin disabled"),
        (status = 400, description = "Version is not a valid version string"),
        (status = 404, description = "Plugin or version not found")
    ),
    tag = "ferrofin"
)]
async fn disable_plugin(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(plugin_id), version)): Path<(DotnetGuid, String)>,
) -> Result<Response, ApiError> {
    require_admin(&state, &auth).await?;
    if let Some(rejection) = version_rejection(&state, plugin_id, &version).await? {
        return Ok(rejection);
    }
    state
        .plugins
        .disable_plugin(plugin_id)
        .await
        .map_err(refused)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE /Plugins/{pluginId}` — uninstall a plugin.
///
/// A staged WASM plugin is really removed. A plugin that reports
/// `CanUninstall: false` — Jellyfin's six in-tree metadata providers — is
/// ignored with a warning and answered `204`, which is what upstream's
/// `InstallationManager.UninstallPlugin` + `PluginsController` do. A
/// compiled-in extension (which reports `CanUninstall: true` only to surface
/// jellyfin-web's toggle) yields `400`, and an unknown id `404` — never a faked
/// success.
#[utoipa::path(
    delete,
    path = "/Plugins/{pluginId}",
    params(("pluginId" = String, Path, description = "Plugin id")),
    responses(
        (status = 204, description = "Plugin uninstalled, or non-removable and ignored"),
        (status = 400, description = "Compiled-in extension cannot be uninstalled"),
        (status = 404, description = "Plugin not found")
    ),
    tag = "ferrofin"
)]
async fn uninstall_plugin(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(plugin_id)): Path<DotnetGuid>,
) -> Result<StatusCode, ApiError> {
    require_admin(&state, &auth).await?;
    state
        .plugins
        .remove_plugin(plugin_id)
        .await
        .map_err(refused)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /Plugins/{pluginId}/{version}` — uninstall a plugin by version.
#[utoipa::path(
    delete,
    path = "/Plugins/{pluginId}/{version}",
    params(
        ("pluginId" = String, Path, description = "Plugin id"),
        ("version" = String, Path, description = "Plugin version")
    ),
    responses(
        (status = 204, description = "Plugin uninstalled, or non-removable and ignored"),
        (status = 400, description = "Version is not a valid version string, or a compiled-in extension cannot be uninstalled"),
        (status = 404, description = "Plugin not found")
    ),
    tag = "ferrofin"
)]
async fn uninstall_plugin_by_version(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(plugin_id), version)): Path<(DotnetGuid, String)>,
) -> Result<Response, ApiError> {
    require_admin(&state, &auth).await?;
    if let Some(rejection) = blank_route_values([("version", version.as_str())]) {
        return Ok(rejection);
    }
    // A staged WASM plugin is removable before it is in the registry (the
    // artifact exists, the descriptor does not), so a registry miss here still
    // falls through to `remove_plugin`, which looks for the file first. The
    // version gate only applies to a plugin the registry KNOWS; on a miss, a
    // version that is no `Version` is the binder's 400 when nothing was staged
    // under the id either.
    if state.plugins.get_plugin(plugin_id).await?.is_some()
        && let Some(rejection) = version_rejection(&state, plugin_id, &version).await?
    {
        return Ok(rejection);
    }
    match state.plugins.remove_plugin(plugin_id).await {
        Err(ServiceError::NotFound(_)) if parse_dotnet_version(&version).is_none() => {
            Ok(not_a_version(&version))
        }
        removed => {
            removed.map_err(refused)?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
    }
}

/// `GET /Plugins/{pluginId}/{version}/Image` — a plugin's bundled image.
#[utoipa::path(
    get,
    path = "/Plugins/{pluginId}/{version}/Image",
    params(
        ("pluginId" = String, Path, description = "Plugin id"),
        ("version" = String, Path, description = "Plugin version")
    ),
    responses(
        (status = 200, description = "Image returned"),
        (status = 400, description = "Version is not a valid version string"),
        (status = 404, description = "Plugin, version or image not found")
    ),
    tag = "ferrofin"
)]
async fn get_plugin_image(
    State(state): State<AppState>,
    Path((DotnetGuid(plugin_id), version)): Path<(DotnetGuid, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    // No auth extractor: this is the ONE action upstream marks
    // `[AllowAnonymous]` (v10.11.8 PluginsController.cs:221), against the
    // controller's class-level `RequiresElevation`.
    if let Some(rejection) = version_rejection(&state, plugin_id, &version).await? {
        return Ok(rejection);
    }
    let Some(image) = state.plugins.plugin_image(plugin_id).await? else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    let mut response = match image.source {
        // `PhysicalFile(imagePath, MimeTypes.GetMimeType(imagePath))`: the
        // two-argument overload, so a `Range` is ignored, and the file's
        // `Last-Modified` answers an `If-Modified-Since` with a `304`.
        PluginImageSource::File(path) => {
            let mut response =
                serve_static_file_without_ranges(&path.to_string_lossy(), request).await?;
            if let (Some(value), Ok(content_type)) = (
                response.headers_mut().get_mut(header::CONTENT_TYPE),
                HeaderValue::from_str(&image.content_type),
            ) {
                *value = content_type;
            }
            response
        }
        PluginImageSource::Bytes(data) => {
            ([(header::CONTENT_TYPE, image.content_type)], data).into_response()
        }
    };
    // `Response.Headers.ContentDisposition = "attachment"` before either
    // file result, so a `304` carries it too.
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment"),
    );
    Ok(response)
}

/// `POST /Plugins/{pluginId}/Manifest` — read a plugin's manifest.
///
/// Jellyfin models `GetPluginManifest` as a `POST`; it is a read. Returns a
/// manifest projected from the descriptor, or `404` when the plugin is unknown.
#[utoipa::path(
    post,
    path = "/Plugins/{pluginId}/Manifest",
    params(("pluginId" = String, Path, description = "Plugin id")),
    responses(
        (status = 200, description = "Manifest returned", body = PluginManifest),
        (status = 403, description = "Administrator access required"),
        (status = 404, description = "Plugin not found")
    ),
    tag = "ferrofin"
)]
async fn get_plugin_manifest(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(plugin_id)): Path<DotnetGuid>,
) -> Result<Json<PluginManifest>, ApiError> {
    require_admin(&state, &auth).await?;
    let Some(d) = state.plugins.get_plugin(plugin_id).await? else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    // `PluginManifest` is the wire type upstream returns here, and it is the one
    // DTO in the API that is camelCase (every property carries an explicit
    // `[JsonPropertyName]`), with `Id` spelled `guid`. The vendored contract
    // carries no `PluginManifest` schema component, which is why the Layer-1
    // sweep could never see the shape — but
    // `MediaBrowser.Common/Plugins/PluginManifest.cs` pins it exactly. Ferrofin
    // used to hand-roll five PascalCase keys and a hyphenated `Id` here, which
    // shares not one key with what a client reads. See
    // [`PluginManifest::manifestless`] for why the descriptive fields are empty:
    // a plugin with no `meta.json` on disk gets a dummy record carrying only
    // id/name/version/status, which is exactly Ferrofin's situation for every
    // plugin it has.
    // The saved status, never `Restart`: upstream returns `plugin.Manifest`,
    // and only `LocalPlugin.GetPluginInfo` applies `RestartRequired`.
    let status = saved_status(&d);
    Ok(Json(PluginManifest::manifestless(
        d.id, d.name, d.version, status,
    )))
}

/// `GET /Repositories` — the configured package repositories.
#[utoipa::path(
    get,
    path = "/Repositories",
    responses((status = 200, description = "Repositories returned", body = [RepositoryInfo])),
    tag = "ferrofin"
)]
async fn get_repositories(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Json<Vec<RepositoryInfo>>, ApiError> {
    Ok(Json(state.plugins.get_repositories().await?))
}

/// `POST /Repositories` — replace the configured package repositories.
#[utoipa::path(
    post,
    path = "/Repositories",
    request_body = [RepositoryInfo],
    responses((status = 204, description = "Repositories updated")),
    tag = "ferrofin"
)]
async fn set_repositories(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    JsonSeqBody(repositories): JsonSeqBody<Vec<RepositoryInfo>>,
) -> Result<StatusCode, ApiError> {
    require_admin(&state, &auth).await?;
    state.plugins.set_repositories(repositories).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /Packages` — packages available from the enabled repositories.
///
/// Port of `PackageController.GetPackages`, which returns
/// `_installationManager.GetAvailablePackages()` and nothing else: the enabled
/// repositories' manifests, ABI-filtered and merged by package identity.
#[utoipa::path(
    get,
    path = "/Packages",
    responses((status = 200, description = "Available packages returned", body = [PackageInfo])),
    tag = "ferrofin"
)]
async fn get_packages(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Json<Vec<PackageInfo>>, ApiError> {
    Ok(Json(state.plugins.list_packages().await?))
}

/// Binds an `assemblyGuid` query parameter the way ASP.NET binds a `Guid?`:
/// absent, empty, or WHITESPACE-ONLY is `None`, a value is parsed with the
/// .NET format set, and anything unparseable is a `400` before the action body
/// ever runs.
///
/// The whitespace arm is not a guess: `SimpleTypeModelBinder` runs the value
/// through `TypeConverter.ConvertFrom`, which trims, so a whitespace-only value
/// reaches the action as null rather than as a binding failure. Measured on the
/// pair before this was ported — `GET /Packages/{name}?assemblyGuid=%20` was
/// 400 on Ferrofin and 200 on Jellyfin, while the empty and absent spellings
/// already agreed. Same class as the query-binding fix batch S1 landed for
/// every `Option<Uuid>`; this field is an `Option<String>` parsed here, so that
/// sweep did not reach it.
fn parse_assembly_guid(raw: Option<&str>) -> Result<Option<Uuid>, ProblemDetails> {
    match raw.map(str::trim).filter(|g| !g.is_empty()) {
        Some(raw) => Ok(Some(
            ferrofin_util::guid_extensions::parse_dotnet_guid(raw)
                .ok_or_else(|| crate::query::invalid_value("assemblyGuid", raw))?,
        )),
        None => Ok(None),
    }
}

/// `{name}`, the `[FromRoute, Required] string` of `GetPackageInfo` and
/// `InstallPackage`.
struct PackageName;

impl RouteParameter for PackageName {
    const NAME: &'static str = "name";
}

/// `GET /Packages/{name}` — a package by name or assembly GUID.
///
/// Port of `PackageController.GetPackageInfo`:
///
/// ```text
/// if (IsBundledPlugin(name, assemblyGuid)) return NotFound();   // before any repository fetch
/// var packages = await _installationManager.GetAvailablePackages();
/// var result = _installationManager.FilterPackages(packages, name, assemblyGuid ?? default).FirstOrDefault();
/// if (result is null) return NotFound();
/// ```
///
/// `FilterPackages` treats guid and name as **alternatives** and the guid wins,
/// so a supplied `assemblyGuid` selects on its own; an all-zeros guid is
/// `IsEmpty()` and falls through to the name. The guid is bound by ASP.NET as a
/// `Guid?`, so its accepted spellings are exactly `Guid.TryParse`'s and anything
/// else is a `400` from model binding — which is
/// [`parse_dotnet_guid`](ferrofin_util::guid_extensions::parse_dotnet_guid), not
/// `Uuid::parse_str`. The two are NOT the same set, measured live against the
/// 10.11.8 oracle: `Uuid::parse_str` rejects the parenthesised `(guid)` and
/// hex-object `{0x…}` spellings .NET takes, and accepts a `urn:uuid:` prefix
/// .NET refuses. String-comparing one spelling was the original bug — Ferrofin
/// serialises every guid dashless, so the value the dashboard echoes back out of
/// `/Plugins` never matched.
#[utoipa::path(
    get,
    path = "/Packages/{name}",
    params(("name" = String, Path, description = "Package name")),
    responses(
        (status = 200, description = "Package returned", body = PackageInfo),
        (status = 404, description = "Package not found")
    ),
    tag = "ferrofin"
)]
async fn get_package_info(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
    RequiredRouteString(name, _): RequiredRouteString<PackageName>,
    Query(query): Query<PackageInfoQuery>,
) -> Result<Json<PackageInfo>, ApiError> {
    let assembly_guid = parse_assembly_guid(query.assembly_guid.as_deref())?;
    let package = state
        .plugins
        .find_package(Some(name.as_str()), assembly_guid)
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    Ok(Json(package))
}

/// Query parameters for `GET /Packages/{name}`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageInfoQuery {
    /// Optional assembly GUID to disambiguate same-named packages.
    #[serde(default)]
    assembly_guid: Option<String>,
}

/// Query parameters for `POST /Packages/Installed/{name}` — what jellyfin-web
/// sends alongside the path name (all optional per the contract).
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallPackageQuery {
    /// The package guid; wins over the name when present.
    #[serde(default)]
    assembly_guid: Option<String>,
    /// A specific version to install; newest when absent.
    #[serde(default)]
    version: Option<String>,
    /// Restrict resolution to one repository's versions.
    #[serde(default)]
    repository_url: Option<String>,
}

/// `POST /Packages/Installed/{name}` — install a package from the configured
/// repositories.
///
/// A plugin bundled with the server (`CanUninstall: false`) is a `404` before
/// any repository is fetched (`PackageController.IsBundledPlugin`).
///
/// The manager downloads, verifies (checksum + component validation), and
/// stages the WASM plugin; it activates on the next restart
/// (`SystemInfo.HasPendingRestart` flips true, matching Jellyfin's flow).
#[utoipa::path(
    post,
    path = "/Packages/Installed/{name}",
    params(
        ("name" = String, Path, description = "Package name"),
        ("assemblyGuid" = Option<String>, Query, description = "Package guid (wins over name)"),
        ("version" = Option<String>, Query, description = "Version to install (newest when absent)"),
        ("repositoryUrl" = Option<String>, Query, description = "Restrict to one repository"),
    ),
    responses(
        (status = 204, description = "Package installed; restart required to activate"),
        (status = 404, description = "No such package or version"),
    ),
    tag = "ferrofin"
)]
async fn install_package(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    RequiredRouteString(name, _): RequiredRouteString<PackageName>,
    Query(query): Query<InstallPackageQuery>,
) -> Result<StatusCode, ApiError> {
    require_admin(&state, &auth).await?;
    let assembly_guid = parse_assembly_guid(query.assembly_guid.as_deref())?;
    // Only a cancel stops the install, not a client that hangs up: upstream
    // passes `InstallPackage` no request token.
    crate::handlers::run_detached(async move {
        state
            .plugins
            .install_package(
                &name,
                assembly_guid,
                query.version.as_deref().filter(|v| !v.is_empty()),
                query.repository_url.as_deref().filter(|r| !r.is_empty()),
            )
            .await
            .map_err(refused)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /Packages/Installing/{packageId}` — cancel a running install.
///
/// Answers `204` whether or not one runs. The install it cancels stages
/// nothing, and its `POST /Packages/Installed/{name}` answers `500`.
#[utoipa::path(
    delete,
    path = "/Packages/Installing/{packageId}",
    params(("packageId" = String, Path, description = "Package id")),
    responses((status = 204, description = "Installation cancelled")),
    tag = "ferrofin"
)]
async fn cancel_package_installation(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path(DotnetGuid(package_id)): Path<DotnetGuid>,
) -> Result<StatusCode, ApiError> {
    require_admin(&state, &auth).await?;
    state.plugins.cancel_installation(package_id);
    Ok(StatusCode::NO_CONTENT)
}

/// Credential-bearing request headers a guest must never see (the WIT
/// guarantees the resolved identity fields are the only auth facts).
const CREDENTIAL_HEADERS: [&str; 5] = [
    "authorization",
    "cookie",
    "x-emby-token",
    "x-emby-authorization",
    "x-mediabrowser-token",
];

/// Response headers the guest never sets. Framing and hop-by-hop headers
/// belong to the transport (forwarding them fights hyper's own framing). The
/// rest decide what a browser lets the response do on the server's origin,
/// where jellyfin-web keeps every user's token, so the host owns them: no
/// cookies, no wiping the origin's storage, and the policy below.
const RESERVED_RESPONSE_HEADERS: [&str; 11] = [
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "set-cookie",
    "clear-site-data",
    "content-security-policy",
    "x-content-type-options",
];

/// The policy on every plugin-routed response: a document the guest serves
/// runs in an opaque origin (`sandbox` without `allow-same-origin`), so its
/// script cannot read the server origin's storage or cookies. Assets and API
/// answers a settings page fetches are unaffected (a CSP binds the document
/// it arrives with).
const PLUGIN_CONTENT_SECURITY_POLICY: &str = "sandbox allow-scripts allow-forms allow-popups";

/// Max inbound body for a plugin-routed request — an abuse guard on an
/// anonymous surface, not a tuning knob (plugin APIs move JSON, not media).
const PLUGIN_REQUEST_BODY_MAX: usize = 1024 * 1024;

/// `ANY /Plugins/{pluginId}/web/{*path}` — a runtime plugin's own URL space.
///
/// Reachable WITHOUT authentication (plugin pages load assets via plain
/// `<script src>` tags, exactly like upstream plugin controllers marked
/// `[AllowAnonymous]`), except where the plugin keeps a page for signed-in
/// users or administrators: the host answers 401 or 403 there by the caller's
/// resolved identity, which is forwarded to the guest otherwise. The guest
/// runs sandboxed, deadline-bound and breaker-protected; unknown or disabled
/// plugins 404, and a plugin with no room for another request answers 503 at
/// once rather than queueing it.
async fn plugin_web_request(
    axum::extract::State(state): axum::extract::State<AppState>,
    method: axum::http::Method,
    Path((DotnetGuid(plugin_id), rest)): Path<(DotnetGuid, String)>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let Some(dispatch) = state.plugin_routes.clone() else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    // The caller's identity, resolved by the auth middleware — forwarded as
    // plain facts, never the token, and only when Jellyfin's default policy
    // admits the caller (an upstream `[Authorize]` plugin controller never
    // sees one it rejects): a disabled account, a remote call without remote
    // access, or a child outside its schedule reaches the guest as anonymous.
    let (parts, body) = request.into_parts();
    let resolved = parts
        .extensions
        .get::<ferrofin_traits::options::AuthorizationInfo>()
        .cloned()
        .filter(|info| info.is_authenticated);
    let auth = match resolved {
        Some(info) => crate::auth::default_authorization(info, &parts, &state, true)
            .await
            .ok(),
        None => None,
    };
    let is_admin = match &auth {
        Some(info) => crate::auth::is_administrator_identity(&state, info)
            .await
            .unwrap_or(false),
        None => false,
    };
    let body = axum::body::to_bytes(body, PLUGIN_REQUEST_BODY_MAX)
        .await
        .map_err(|_| {
            ApiError::BadRequest(format!(
                "request body exceeds the {PLUGIN_REQUEST_BODY_MAX}-byte plugin route limit"
            ))
        })?;
    // The WIT guarantees a guest NEVER sees credentials: strip the auth
    // headers and the `api_key` query parameter before forwarding — the
    // resolved identity fields are the only auth facts a plugin gets.
    let query = raw_query
        .unwrap_or_default()
        .split('&')
        .filter(|pair| {
            form_urlencoded::parse(pair.as_bytes())
                .next()
                .is_none_or(|(key, _)| {
                    !key.eq_ignore_ascii_case("api_key") && !key.eq_ignore_ascii_case("apikey")
                })
        })
        .collect::<Vec<_>>()
        .join("&");
    let web_request = ferrofin_traits::plugins::PluginWebRequest {
        method: method.to_string(),
        path: format!("/{rest}"),
        query,
        headers: headers
            .iter()
            .filter(|(n, _)| !CREDENTIAL_HEADERS.contains(&n.as_str()))
            .map(|(n, v)| {
                (
                    n.to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body: (!body.is_empty()).then(|| body.to_vec()),
        user_id: auth
            .as_ref()
            .and_then(|info| info.user.as_ref())
            .and_then(|u| Uuid::parse_str(&u.id).ok()),
        is_admin,
        is_authenticated: auth.is_some(),
    };
    let Some(reply) = dispatch.handle(plugin_id, web_request).await? else {
        return Err(ApiError::Problem(ProblemStatus::NotFound));
    };
    let mut response = axum::http::Response::builder()
        .status(
            axum::http::StatusCode::from_u16(reply.status)
                .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
        )
        .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(
            axum::http::header::CONTENT_SECURITY_POLICY,
            PLUGIN_CONTENT_SECURITY_POLICY,
        );
    for (name, value) in reply.headers {
        // Invalid guest-supplied header names/values are dropped, not fatal.
        if RESERVED_RESPONSE_HEADERS
            .iter()
            .any(|r| name.eq_ignore_ascii_case(r))
        {
            continue;
        }
        if let (Ok(n), Ok(v)) = (
            axum::http::HeaderName::try_from(name.as_str()),
            axum::http::HeaderValue::try_from(value.as_str()),
        ) {
            response = response.header(n, v);
        }
    }
    Ok(response
        .body(axum::body::Body::from(reply.body))
        .unwrap_or_else(|_| axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/Plugins", get(get_plugins))
        .route(
            "/Plugins/{pluginId}/Configuration",
            // A settings page saves its whole configuration in one request
            // (JavaScript Injector keeps every script in it), which Kestrel
            // takes up to its default request size.
            get(get_plugin_configuration)
                .post(update_plugin_configuration.layer(upload_body_limit())),
        )
        .route("/Plugins/{pluginId}/{version}/Enable", post(enable_plugin))
        .route(
            "/Plugins/{pluginId}/{version}/Disable",
            post(disable_plugin),
        )
        .route("/Plugins/{pluginId}", delete(uninstall_plugin))
        .route(
            "/Plugins/{pluginId}/{version}",
            delete(uninstall_plugin_by_version),
        )
        .route("/Plugins/{pluginId}/{version}/Image", get(get_plugin_image))
        .route("/Plugins/{pluginId}/Manifest", post(get_plugin_manifest))
        .route(
            "/Repositories",
            get(get_repositories).post(set_repositories),
        )
        .route("/Packages", get(get_packages))
        .route("/Packages/{name}", get(get_package_info))
        .route("/Packages/Installed/{name}", post(install_package))
        .route(
            "/Packages/Installing/{packageId}",
            delete(cancel_package_installation),
        )
        // The runtime plugins' own URL space (any method — the guest routes).
        .route(
            "/Plugins/{pluginId}/web/{*path}",
            axum::routing::any(plugin_web_request),
        )
}

crate::query::query_parameters! {
    PackageInfoQuery {} => [("get", "/Packages/{name}")];
    InstallPackageQuery {} => [("post", "/Packages/Installed/{name}")];
}

#[cfg(test)]
mod tests {
    use super::{parse_assembly_guid, without_nulls};

    /// A document with no null property, and one that is not JSON, are served
    /// byte for byte, key order included; only a null property is dropped.
    #[test]
    fn only_a_document_with_null_properties_is_rewritten() {
        let ordered = br#"{"Zed":1,"Alpha":[null,{"b":2}]}"#.to_vec();
        assert_eq!(without_nulls(ordered.clone()), ordered);
        let not_json = b"not json".to_vec();
        assert_eq!(without_nulls(not_json.clone()), not_json);
        let stripped: serde_json::Value =
            serde_json::from_slice(&without_nulls(br#"{"Zed":null,"Alpha":1}"#.to_vec()))
                .expect("json");
        assert_eq!(stripped, serde_json::json!({"Alpha": 1}));
    }

    /// ASP.NET's `SimpleTypeModelBinder` runs a query value through
    /// `TypeConverter.ConvertFrom`, which trims — so absent, empty and
    /// whitespace-only all reach the action as `null`, and only a non-blank
    /// unparseable value is a binding failure.
    ///
    /// Measured on the parity pair before the whitespace arm was ported:
    /// `GET /Packages/{name}?assemblyGuid=%20` was 400 on Ferrofin and 200 on
    /// Jellyfin. The row was recorded deep-verified while that divergence was
    /// live, which is what this test exists to stop.
    #[test]
    fn a_blank_assembly_guid_binds_to_none_the_way_asp_net_does() {
        for blank in [None, Some(""), Some(" "), Some("   "), Some("\t")] {
            assert_eq!(
                parse_assembly_guid(blank).expect("blank binds, never 400"),
                None,
                "blank spelling {blank:?} must bind to None"
            );
        }
    }

    #[test]
    fn a_real_assembly_guid_still_parses_and_junk_is_still_a_400() {
        let parsed = parse_assembly_guid(Some("a9d1d2d0-0000-4000-8000-000000000000"))
            .expect("a valid guid parses");
        assert!(parsed.is_some());
        // Surrounding whitespace is trimmed, not rejected — same converter.
        assert_eq!(
            parse_assembly_guid(Some(" a9d1d2d0-0000-4000-8000-000000000000 "))
                .expect("a padded guid parses"),
            parsed
        );
        assert!(
            parse_assembly_guid(Some("not-a-guid")).is_err(),
            "a non-blank unparseable value is still a binding failure"
        );
    }
}
