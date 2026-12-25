//! `SessionController` — session listing, remote commands, capabilities, logout.
//!
//! Ports Jellyfin's `SessionController`:
//!
//! - `GET  /Sessions` — list sessions visible to the caller.
//! - `POST /Sessions/{sessionId}/Viewing` — browse a client to an item.
//! - `POST /Sessions/{sessionId}/Playing` — play items on a client.
//! - `POST /Sessions/{sessionId}/Playing/{command}` — issue a playstate command.
//! - `POST /Sessions/{sessionId}/System/{command}` — issue a system command.
//! - `POST /Sessions/{sessionId}/Command/{command}` — issue a general command.
//! - `POST /Sessions/{sessionId}/Command` — issue a full general command.
//! - `POST /Sessions/{sessionId}/Message` — display a message on a client.
//! - `POST`/`DELETE /Sessions/{sessionId}/User/{userId}` — add / remove a guest.
//! - `POST /Sessions/Capabilities` — post capability flags for a device.
//! - `POST /Sessions/Capabilities/Full` — post the full capability object.
//! - `POST /Sessions/Viewing` — report the item a session is now viewing.
//! - `POST /Sessions/Logout` — report the caller's session ended.
//! - `GET  /Auth/Providers` — list authentication providers.
//! - `GET  /Auth/PasswordResetProviders` — list password-reset providers.

use std::collections::HashMap;

use axum::extract::{DefaultBodyLimit, State};
use axum::handler::Handler;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ferrofin_model::data::{BaseItemKind, MediaType};
use ferrofin_model::dto::{ClientCapabilitiesDto, NameIdPair, SessionInfoDto};
use ferrofin_model::secret::Secret;
use ferrofin_model::session::{
    BrowseRequest, ClientCapabilities, GeneralCommand, GeneralCommandType, MessageCommand,
    PlayCommand, PlayRequest, PlaystateCommand, PlaystateRequest,
};
use ferrofin_traits::error::ServiceError;
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use uuid::Uuid;

use crate::auth::{RequireAdmin, RequireAuth};
use crate::error::ApiError;
use crate::extract::{
    DotnetGuid, JsonBody, Path, ProblemDetails, Query, RequiredRouteString, RouteParameter,
};
use crate::handlers::items::effective_user_id;
use crate::handlers::query_parse::{defined_enum, parse_csv_enums_lenient, parse_csv_uuids};
use crate::handlers::session_ctx::current_session_id;
use crate::query::bind_route_enum;
use crate::state::AppState;

/// The largest body `POST /Sessions/Capabilities/Full` reads, in bytes; a
/// larger one is a `413`.
///
/// The capabilities are kept with the session and, for good, with the device,
/// and a `DeviceProfile` takes far more memory than its JSON (each `{}` of its
/// `CodecProfiles` is about 128 bytes), so the 2 MiB every other JSON route
/// reads could hold about 90 MB per copy. jellyfin-web's body is about 14 KB. A
/// fixed constant, not a setting (owner decision, gl-1491, 2026-12-23).
const MAX_CAPABILITIES_BODY_BYTES: usize = 256 * 1024;

/// Query parameters for `GET /Sessions`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetSessionsQuery {
    /// Filter to sessions a given user may remote-control.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    controllable_by_user_id: Option<Uuid>,
    /// Filter by device id.
    #[serde(default)]
    device_id: Option<String>,
    /// Filter to sessions active in the last n seconds.
    #[serde(default)]
    active_within_seconds: Option<i32>,
}

/// `GET /Sessions` — the sessions visible to the caller.
///
/// Port of `SessionController.GetSessions`.
#[utoipa::path(
    get,
    path = "/Sessions",
    responses((status = 200, description = "List of sessions (Vec<SessionInfoDto>)")),
    tag = "ferrofin"
)]
async fn get_sessions(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<GetSessionsQuery>,
) -> Result<Json<Vec<SessionInfoDto>>, ApiError> {
    // C# `controllableByUserId is null ? null : RequestHelpers.GetUserId(User,
    // controllableByUserId)`: the filter is only resolved when the caller
    // actually sent one, and naming another user needs the administrator role.
    let controllable_by_user_id = match query.controllable_by_user_id {
        Some(id) => Some(effective_user_id(&state, &auth, Some(id)).await?),
        None => None,
    };
    let sessions = state
        .sessions
        .get_sessions(
            auth.user_id(),
            query.device_id.as_deref(),
            query.active_within_seconds,
            controllable_by_user_id,
            auth.is_api_key,
        )
        .await?;
    Ok(Json(sessions))
}

/// Query parameters for `POST /Sessions/{sessionId}/Viewing`.
///
/// The `item*` prefix mirrors the vendored query-parameter names (`itemType` /
/// `itemId` / `itemName`), so the shared prefix is intentional.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_field_names)]
struct DisplayContentQuery {
    /// The type of item to browse to: `[FromQuery, Required] BaseItemKind`,
    /// which the binder refuses undefined.
    #[serde(deserialize_with = "crate::handlers::query_parse::defined_enum")]
    item_type: BaseItemKind,
    /// The id of the item.
    item_id: String,
    /// The name of the item.
    item_name: String,
}

/// `{sessionId}`, the `[FromRoute, Required] string` of every
/// `SessionController` action that names a session in its route.
struct SessionId;

impl RouteParameter for SessionId {
    const NAME: &'static str = "sessionId";
}

/// `POST /Sessions/{sessionId}/Viewing` — browse a client to an item.
///
/// Port of `SessionController.DisplayContent`.
#[utoipa::path(
    post,
    path = "/Sessions/{sessionId}/Viewing",
    params(("sessionId" = String, Path, description = "The session id")),
    responses((status = 204, description = "Instruction sent to session")),
    tag = "ferrofin"
)]
async fn display_content(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    Query(query): Query<DisplayContentQuery>,
) -> Result<StatusCode, ApiError> {
    let command = BrowseRequest {
        item_id: Some(query.item_id),
        item_name: Some(query.item_name),
        item_type: query.item_type,
    };
    // Browse is a general command carrying the browse payload as arguments (C#
    // `SendBrowseCommand` builds a `DisplayContent` general command).
    let mut arguments = HashMap::new();
    arguments.insert("ItemType".to_owned(), Some(enum_token(&command.item_type)));
    if let Some(id) = &command.item_id {
        arguments.insert("ItemId".to_owned(), Some(id.clone()));
    }
    if let Some(name) = &command.item_name {
        arguments.insert("ItemName".to_owned(), Some(name.clone()));
    }
    let controlling_id = current_session_id(&state, &auth).await?;
    // Upstream's `SendBrowseCommand` builds the command without a controlling
    // user and `SendGeneralCommand` does not stamp one, so the client receives
    // the nil id (unlike the `/Command` routes, whose controller sets it).
    let general = GeneralCommand {
        name: GeneralCommandType::DisplayContent,
        controlling_user_id: Uuid::nil(),
        arguments,
    };
    state
        .sessions
        .send_general_command(&controlling_id, &session_id, &general)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for `POST /Sessions/{sessionId}/Playing`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayQuery {
    /// The type of play command (`PlayNow`/`PlayNext`/`PlayLast`).
    play_command: PlayCommand,
    /// Comma-delimited item ids to play. `CommaDelimitedCollectionModelBinder`
    /// binds an absent or empty one to an empty `Guid[]`, which `[Required]`
    /// accepts: the command goes out with no items.
    #[serde(default)]
    item_ids: Option<String>,
    #[serde(default)]
    start_position_ticks: Option<i64>,
    #[serde(default)]
    media_source_id: Option<String>,
    #[serde(default)]
    audio_stream_index: Option<i32>,
    #[serde(default)]
    subtitle_stream_index: Option<i32>,
    #[serde(default)]
    start_index: Option<i32>,
}

/// `POST /Sessions/{sessionId}/Playing` — play items on a client.
///
/// Port of `SessionController.Play`.
#[utoipa::path(
    post,
    path = "/Sessions/{sessionId}/Playing",
    params(("sessionId" = String, Path, description = "The session id")),
    responses((status = 204, description = "Instruction sent to session")),
    tag = "ferrofin"
)]
async fn play(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    Query(query): Query<PlayQuery>,
) -> Result<StatusCode, ApiError> {
    let play_request = PlayRequest {
        item_ids: parse_csv_uuids(query.item_ids.as_deref())?,
        start_position_ticks: query.start_position_ticks,
        play_command: query.play_command,
        media_source_id: query.media_source_id,
        audio_stream_index: query.audio_stream_index,
        subtitle_stream_index: query.subtitle_stream_index,
        start_index: query.start_index,
        ..PlayRequest::default()
    };
    let controlling_id = current_session_id(&state, &auth).await?;
    state
        .sessions
        .send_play_command(&controlling_id, &session_id, &play_request)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for `POST /Sessions/{sessionId}/Playing/{command}`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaystateQuery {
    #[serde(default)]
    seek_position_ticks: Option<i64>,
    #[serde(default)]
    controlling_user_id: Option<String>,
}

/// `POST /Sessions/{sessionId}/Playing/{command}` — issue a playstate command.
///
/// Port of `SessionController.SendPlaystateCommand`.
#[utoipa::path(
    post,
    path = "/Sessions/{sessionId}/Playing/{command}",
    params(
        ("sessionId" = String, Path, description = "The session id"),
        ("command" = String, Path, description = "The playstate command")
    ),
    responses((status = 204, description = "Playstate command sent to session")),
    tag = "ferrofin"
)]
async fn send_playstate_command(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    Path((_, command)): Path<(String, String)>,
    Query(query): Query<PlaystateQuery>,
) -> Result<Response, ApiError> {
    let command = match bind_route_enum(
        &command,
        "command",
        <PlaystateCommand as serde::Deserialize>::deserialize,
    ) {
        Ok(command) => command,
        Err(problem) => return Ok(problem.into_response()),
    };
    let request = PlaystateRequest {
        command,
        controlling_user_id: query.controlling_user_id,
        seek_position_ticks: query.seek_position_ticks,
    };
    let controlling_id = current_session_id(&state, &auth).await?;
    state
        .sessions
        .send_playstate_command(&controlling_id, &session_id, &request)
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /Sessions/{sessionId}/System/{command}` — issue a system command.
///
/// Port of `SessionController.SendSystemCommand` (a general command whose name is
/// the system command).
#[utoipa::path(
    post,
    path = "/Sessions/{sessionId}/System/{command}",
    params(
        ("sessionId" = String, Path, description = "The session id"),
        ("command" = String, Path, description = "The system command")
    ),
    responses((status = 204, description = "System command sent to session")),
    tag = "ferrofin"
)]
async fn send_system_command(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    Path((_, command)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    match bind_route_enum(&command, "command", defined_enum::<_, GeneralCommandType>) {
        Ok(command) => send_named_command(&state, &auth, &session_id, command)
            .await
            .map(IntoResponse::into_response),
        Err(problem) => Ok(problem.into_response()),
    }
}

/// `POST /Sessions/{sessionId}/Command/{command}` — issue a general command.
///
/// Port of `SessionController.SendGeneralCommand`.
#[utoipa::path(
    post,
    path = "/Sessions/{sessionId}/Command/{command}",
    params(
        ("sessionId" = String, Path, description = "The session id"),
        ("command" = String, Path, description = "The general command")
    ),
    responses((status = 204, description = "General command sent to session")),
    tag = "ferrofin"
)]
async fn send_general_command(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    Path((_, command)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    match bind_route_enum(&command, "command", defined_enum::<_, GeneralCommandType>) {
        Ok(command) => send_named_command(&state, &auth, &session_id, command)
            .await
            .map(IntoResponse::into_response),
        Err(problem) => Ok(problem.into_response()),
    }
}

/// `POST /Sessions/{sessionId}/Command` — issue a full general command.
///
/// Port of `SessionController.SendFullGeneralCommand`.
#[utoipa::path(
    post,
    path = "/Sessions/{sessionId}/Command",
    params(("sessionId" = String, Path, description = "The session id")),
    request_body = GeneralCommand,
    responses((status = 204, description = "Full general command sent to session")),
    tag = "ferrofin"
)]
async fn send_full_general_command(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    JsonBody(mut command): JsonBody<GeneralCommand>,
) -> Result<StatusCode, ApiError> {
    let controlling_id = current_session_id(&state, &auth).await?;
    command.controlling_user_id = auth.user_id();
    state
        .sessions
        .send_general_command(&controlling_id, &session_id, &command)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /Sessions/{sessionId}/Message` — display a message on a client.
///
/// Port of `SessionController.SendMessageCommand`.
#[utoipa::path(
    post,
    path = "/Sessions/{sessionId}/Message",
    params(("sessionId" = String, Path, description = "The session id")),
    request_body = MessageCommand,
    responses(
        (status = 204, description = "Message sent"),
        (status = 400, description = "A missing or blank message text")
    ),
    tag = "ferrofin"
)]
async fn send_message_command(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    JsonBody(mut command): JsonBody<MessageCommand>,
) -> Result<Response, ApiError> {
    // `MessageCommand.Text` is `[Required(AllowEmptyStrings = false)]`: model
    // validation refuses a missing, `null` or blank text before the action runs.
    if command.text.trim().is_empty() {
        return Ok(
            ProblemDetails::member_validation("Text", "The Text field is required.")
                .into_response(),
        );
    }
    // C# defaults a header `string.IsNullOrWhiteSpace` matches to "Message from Server".
    if command
        .header
        .as_deref()
        .is_none_or(|h| h.trim().is_empty())
    {
        command.header = Some("Message from Server".to_owned());
    }
    let controlling_id = current_session_id(&state, &auth).await?;
    state
        .sessions
        .send_message_command(&controlling_id, &session_id, &command)
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /Sessions/{sessionId}/User/{userId}` — add a guest user to a session.
///
/// Port of `SessionController.AddUserToSession`.
#[utoipa::path(
    post,
    path = "/Sessions/{sessionId}/User/{userId}",
    params(
        ("sessionId" = String, Path, description = "The session id"),
        ("userId" = String, Path, description = "The user id")
    ),
    responses(
        (status = 204, description = "User added to session"),
        (status = 400, description = "The user does not exist or is the session's own user")
    ),
    tag = "ferrofin"
)]
async fn add_user_to_session(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    Path((_, DotnetGuid(user_id))): Path<(String, DotnetGuid)>,
) -> Result<StatusCode, ApiError> {
    let controlling_id = current_session_id(&state, &auth).await?;
    state
        .sessions
        .assert_can_control(&controlling_id, &session_id)
        .await?;
    // Attaching another user affects that user's playback history. Upstream
    // separately requires administration even when remote control is allowed.
    if !auth.is_api_key
        && auth.user_id() != user_id
        && !auth
            .user_policy
            .as_ref()
            .is_some_and(|p| p.is_administrator)
    {
        return Err(
            ServiceError::Forbidden("cannot attach another user to a session".to_owned()).into(),
        );
    }
    state
        .sessions
        .add_additional_user(&session_id, user_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /Sessions/{sessionId}/User/{userId}` — remove a guest user.
///
/// Port of `SessionController.RemoveUserFromSession`.
#[utoipa::path(
    delete,
    path = "/Sessions/{sessionId}/User/{userId}",
    params(
        ("sessionId" = String, Path, description = "The session id"),
        ("userId" = String, Path, description = "The user id")
    ),
    responses((status = 204, description = "User removed from session")),
    tag = "ferrofin"
)]
async fn remove_user_from_session(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    RequiredRouteString(session_id, _): RequiredRouteString<SessionId>,
    Path((_, DotnetGuid(user_id))): Path<(String, DotnetGuid)>,
) -> Result<StatusCode, ApiError> {
    let controlling_id = current_session_id(&state, &auth).await?;
    state
        .sessions
        .assert_can_control(&controlling_id, &session_id)
        .await?;
    state
        .sessions
        .remove_additional_user(&session_id, user_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for `POST /Sessions/Capabilities`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CapabilitiesQuery {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    playable_media_types: Option<String>,
    #[serde(default)]
    supported_commands: Option<String>,
    #[serde(default)]
    supports_media_control: Option<bool>,
    #[serde(default)]
    supports_persistent_identifier: Option<bool>,
}

/// `POST /Sessions/Capabilities` — post capability flags for a device.
///
/// Port of `SessionController.PostCapabilities`.
#[utoipa::path(
    post,
    path = "/Sessions/Capabilities",
    responses((status = 204, description = "Capabilities posted")),
    tag = "ferrofin"
)]
async fn post_capabilities(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<CapabilitiesQuery>,
) -> Result<StatusCode, ApiError> {
    let controlling_id = current_session_id(&state, &auth).await?;
    let id = match query.id {
        Some(id) if !id.is_empty() => id,
        _ => controlling_id.clone(),
    };
    let playable_media_types: Vec<MediaType> =
        parse_csv_enums_lenient(query.playable_media_types.as_deref());
    let supported_commands: Vec<GeneralCommandType> =
        parse_csv_enums_lenient(query.supported_commands.as_deref());
    let capabilities = ClientCapabilities {
        playable_media_types,
        supported_commands,
        supports_media_control: query.supports_media_control.unwrap_or(false),
        supports_persistent_identifier: query.supports_persistent_identifier.unwrap_or(true),
        ..ClientCapabilities::default()
    };
    state
        .sessions
        .assert_can_control(&controlling_id, &id)
        .await?;
    state
        .sessions
        .report_capabilities(&id, &capabilities)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for `POST /Sessions/Capabilities/Full`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct FullCapabilitiesQuery {
    #[serde(default)]
    id: Option<String>,
}

/// `POST /Sessions/Capabilities/Full` — post the full capability object.
///
/// Port of `SessionController.PostFullCapabilities`.
#[utoipa::path(
    post,
    path = "/Sessions/Capabilities/Full",
    request_body = ClientCapabilitiesDto,
    responses(
        (status = 204, description = "Capabilities updated"),
        (status = 413, description = "Body larger than 256 KiB")
    ),
    tag = "ferrofin"
)]
async fn post_full_capabilities(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<FullCapabilitiesQuery>,
    JsonBody(capabilities): JsonBody<ClientCapabilitiesDto>,
) -> Result<StatusCode, ApiError> {
    let controlling_id = current_session_id(&state, &auth).await?;
    let id = match query.id {
        Some(id) if !id.is_empty() => id,
        _ => controlling_id.clone(),
    };
    state
        .sessions
        .assert_can_control(&controlling_id, &id)
        .await?;
    state
        .sessions
        .report_capabilities(&id, &capabilities.to_client_capabilities())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for `POST /Sessions/Viewing`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportViewingQuery {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    item_id: Option<String>,
}

/// `POST /Sessions/Viewing` — report the item a session is now viewing.
///
/// Port of `SessionController.ReportViewing`.
#[utoipa::path(
    post,
    path = "/Sessions/Viewing",
    responses((status = 204, description = "Session reported to server")),
    tag = "ferrofin"
)]
async fn report_viewing(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<ReportViewingQuery>,
) -> Result<StatusCode, ApiError> {
    let controlling_id = current_session_id(&state, &auth).await?;
    // `ReportNowViewingItem` reads the id with `new Guid(itemId)` and looks it
    // up before it finds the session: a malformed id and the nil id
    // (`GetItemById`'s `ArgumentException`) answer 400 before its 404 or 403.
    let raw_item_id = query.item_id.as_deref().unwrap_or_default();
    let item_id = parse_dotnet_guid(raw_item_id)
        .filter(|id| !id.is_nil())
        .ok_or_else(|| ServiceError::invalid_input(format!("invalid item id {raw_item_id}")))?;
    let session = match query.session_id {
        Some(id) if !id.is_empty() => id,
        _ => controlling_id.clone(),
    };
    state
        .sessions
        .assert_can_control(&controlling_id, &session)
        .await?;
    state
        .sessions
        .report_now_viewing_item(&session, &item_id.to_string())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /Sessions/Logout` — report the caller's session ended.
///
/// Port of `SessionController.ReportSessionEnded` (logs out the caller's token).
#[utoipa::path(
    post,
    path = "/Sessions/Logout",
    responses((status = 204, description = "Session end reported to server")),
    tag = "ferrofin"
)]
async fn report_session_ended(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
) -> Result<StatusCode, ApiError> {
    let token = auth
        .token
        .as_ref()
        .map(Secret::expose)
        .ok_or(ApiError::Unauthenticated("no access token"))?;
    state.sessions.logout(token).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /Auth/Providers` — the authentication providers.
///
/// Port of `SessionController.GetAuthProviders`.
#[utoipa::path(
    get,
    path = "/Auth/Providers",
    responses((status = 200, description = "Auth providers (Vec<NameIdPair>)")),
    tag = "ferrofin"
)]
async fn get_auth_providers(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Json<Vec<NameIdPair>>, ApiError> {
    let providers = state.users.get_authentication_providers().await?;
    Ok(Json(providers))
}

/// `GET /Auth/PasswordResetProviders` — the password-reset providers.
///
/// Port of `SessionController.GetPasswordResetProviders`.
#[utoipa::path(
    get,
    path = "/Auth/PasswordResetProviders",
    responses((status = 200, description = "Password reset providers (Vec<NameIdPair>)")),
    tag = "ferrofin"
)]
async fn get_password_reset_providers(
    State(state): State<AppState>,
    RequireAdmin(_auth): RequireAdmin,
) -> Result<Json<Vec<NameIdPair>>, ApiError> {
    let providers = state.users.get_password_reset_providers().await?;
    Ok(Json(providers))
}

/// Sends a named (argument-less) general command, stamping the caller's user id
/// as the controlling user (C# `SendSystemCommand` / `SendGeneralCommand`).
async fn send_named_command(
    state: &AppState,
    auth: &ferrofin_traits::options::AuthorizationInfo,
    session_id: &str,
    command: GeneralCommandType,
) -> Result<StatusCode, ApiError> {
    let controlling_id = current_session_id(state, auth).await?;
    let general = GeneralCommand {
        name: command,
        controlling_user_id: auth.user_id(),
        arguments: HashMap::new(),
    };
    state
        .sessions
        .send_general_command(&controlling_id, session_id, &general)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The PascalCase serde token for an enum value (used as a command argument).
fn enum_token<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_default()
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/Sessions", get(get_sessions))
        .route("/Sessions/{sessionId}/Viewing", post(display_content))
        .route("/Sessions/{sessionId}/Playing", post(play))
        .route(
            "/Sessions/{sessionId}/Playing/{command}",
            post(send_playstate_command),
        )
        .route(
            "/Sessions/{sessionId}/System/{command}",
            post(send_system_command),
        )
        .route(
            "/Sessions/{sessionId}/Command/{command}",
            post(send_general_command),
        )
        .route(
            "/Sessions/{sessionId}/Command",
            post(send_full_general_command),
        )
        .route("/Sessions/{sessionId}/Message", post(send_message_command))
        .route(
            "/Sessions/{sessionId}/User/{userId}",
            post(add_user_to_session).delete(remove_user_from_session),
        )
        .route("/Sessions/Capabilities", post(post_capabilities))
        .route(
            "/Sessions/Capabilities/Full",
            post(post_full_capabilities.layer(DefaultBodyLimit::max(MAX_CAPABILITIES_BODY_BYTES))),
        )
        .route("/Sessions/Viewing", post(report_viewing))
        .route("/Sessions/Logout", post(report_session_ended))
        .route("/Auth/Providers", get(get_auth_providers))
        .route(
            "/Auth/PasswordResetProviders",
            get(get_password_reset_providers),
        )
}
crate::query::query_parameters! {
    GetSessionsQuery {} => [("get", "/Sessions")];
    DisplayContentQuery {} => [("post", "/Sessions/{sessionId}/Viewing")];
    PlayQuery {
        "itemIds" => ',',
    } => [("post", "/Sessions/{sessionId}/Playing")];
    PlaystateQuery {} => [("post", "/Sessions/{sessionId}/Playing/{command}")];
    CapabilitiesQuery {
        "playableMediaTypes" => ',',
        "supportedCommands" => ',',
    } => [("post", "/Sessions/Capabilities")];
    FullCapabilitiesQuery {} => [("post", "/Sessions/Capabilities/Full")];
    ReportViewingQuery {} => [("post", "/Sessions/Viewing")];
}
