//! The SmartLists routes' seam: the DI boundary between the
//! `/Plugins/SmartLists` handlers in `ferrofin-api` and the SmartLists
//! extension (`ferrofin-extensions::smart_lists::service`), which implements
//! it.
//!
//! Port of the public surface of the plugin's `SmartListController`
//! (`jellyfin-smartlists-plugin` `v12.3.1.0`). The controller's actions
//! return ASP.NET `ActionResult`s whose bodies come in several shapes (a
//! list, `new { message }`, a bare string, a `ProblemDetails`), so each
//! method answers a [`SmartListsReply`]: the status and the body as the
//! action wrote it. The handlers then apply the controller's
//! `SmartListsProblemDetailsAttribute` and write the response.
//!
//! The bodies are [`serde_json::Value`]s so this crate needs none of the
//! extension's types.

use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

use crate::error::ServiceError;

/// A `ProblemDetails` an action builds itself (`new ProblemDetails { Title,
/// Detail, Status }`), or one ASP.NET's `ProblemDetailsFactory` builds for
/// it ([`Self::from_factory`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartListsProblem {
    /// `Title`; the status' standard title fills it when `None`.
    pub title: Option<String>,
    /// `Detail`, the text a caller reads.
    pub detail: Option<String>,
    /// Built by `ProblemDetailsFactory` (the controller's error-body filter,
    /// or `[ApiController]`'s answer to a bare `NotFound()`), which adds the
    /// request's `traceId`; an action's own `ProblemDetails` carries none.
    pub from_factory: bool,
}

impl SmartListsProblem {
    /// An action's own `ProblemDetails`: `new ProblemDetails { Title = title,
    /// Detail = detail }`.
    #[must_use]
    pub fn new(title: &str, detail: impl Into<String>) -> Self {
        Self {
            title: Some(title.to_owned()),
            detail: Some(detail.into()),
            from_factory: false,
        }
    }

    /// What `ProblemDetailsFactory.CreateProblemDetails(status, detail)`
    /// builds: the status' standard title, `detail` and a `traceId`.
    #[must_use]
    pub fn factory(detail: Option<String>) -> Self {
        Self {
            title: None,
            detail,
            from_factory: true,
        }
    }
}

/// An action's body, in the shape the controller wrote it.
#[derive(Debug, Clone, PartialEq)]
pub enum SmartListsBody {
    /// No body (`NoContent()`).
    Empty,
    /// An object or list (`Ok(list)`, `new { message = … }`, `new { error
    /// = … }`).
    Json(Value),
    /// A bare string (`BadRequest("Invalid list ID format")`).
    Text(String),
    /// A `ProblemDetails`.
    Problem(SmartListsProblem),
    /// A body the JSON binder refused (ASP.NET's `[ApiController]` model
    /// state answer, a `400` `ValidationProblemDetails`): each `(key,
    /// complaint)`, `$` keying the document as a whole.
    Validation(Vec<(String, String)>),
    /// A page (`Content(text, content_type)`), written as it is.
    Content {
        /// The `Content-Type` header.
        content_type: String,
        /// The page.
        text: String,
    },
}

/// What one route answers: its status, its body and, for a created list,
/// where it now lives.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartListsReply {
    /// The HTTP status.
    pub status: u16,
    /// The body.
    pub body: SmartListsBody,
    /// `CreatedAtAction`'s target, as a path below the server's root
    /// (`/Plugins/SmartLists/{id}`): the `Location` header.
    pub location: Option<String>,
}

impl SmartListsReply {
    /// `Ok(value)`.
    #[must_use]
    pub fn ok(value: Value) -> Self {
        Self::json(200, value)
    }

    /// `StatusCode(status, value)` with an object or list.
    #[must_use]
    pub fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            body: SmartListsBody::Json(value),
            location: None,
        }
    }

    /// `StatusCode(status, "text")`: a bare string.
    #[must_use]
    pub fn text(status: u16, text: impl Into<String>) -> Self {
        Self {
            status,
            body: SmartListsBody::Text(text.into()),
            location: None,
        }
    }

    /// `StatusCode(status, problem)`.
    #[must_use]
    pub fn problem(status: u16, problem: SmartListsProblem) -> Self {
        Self {
            status,
            body: SmartListsBody::Problem(problem),
            location: None,
        }
    }

    /// `NoContent()`.
    #[must_use]
    pub fn no_content() -> Self {
        Self {
            status: 204,
            body: SmartListsBody::Empty,
            location: None,
        }
    }

    /// A bare `NotFound()`, which `[ApiController]` answers with a factory
    /// `ProblemDetails`.
    #[must_use]
    pub fn not_found() -> Self {
        Self::problem(404, SmartListsProblem::factory(None))
    }

    /// `Forbid()`: a `403` without a body.
    #[must_use]
    pub fn forbid() -> Self {
        Self {
            status: 403,
            body: SmartListsBody::Empty,
            location: None,
        }
    }

    /// `Content(text, content_type)`: a `200` page.
    #[must_use]
    pub fn content(content_type: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: SmartListsBody::Content {
                content_type: content_type.into(),
                text: text.into(),
            },
            location: None,
        }
    }
}

/// The `/Plugins/SmartLists` actions of `SmartListController` that this seam
/// carries.
///
/// Every method answers [`ServiceError::NotFound`] while the SmartLists
/// plugin is disabled (the observable behaviour of a Jellyfin server whose
/// disabled plugin's controller is not registered); any other outcome,
/// errors included, is the action's own [`SmartListsReply`].
#[async_trait]
pub trait SmartListsApi: Send + Sync {
    /// [`ServiceError::NotFound`] while the plugin is disabled, so a handler
    /// answers `404` before it reads the request's body.
    async fn ensure_enabled(&self) -> Result<(), ServiceError>;

    /// `GET /Plugins/SmartLists?type=` (`GetSmartLists`): every list, or
    /// those of `list_type` (`Playlist` or `Collection`, any case).
    async fn get_lists(&self, list_type: Option<String>) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/{id}` (`GetSmartList`).
    async fn get_list(&self, id: &str) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists?skipRefresh=` (`CreateSmartList`): `body`
    /// is the request's JSON, `None` for an empty body; `caller` is the
    /// signed-in user (none for an API key), who owns a new collection when
    /// the body names no owner.
    async fn create_list(
        &self,
        body: Option<Value>,
        skip_refresh: bool,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `PUT /Plugins/SmartLists/{id}?skipRefresh=` (`UpdateSmartList`);
    /// `caller` is the signed-in user (none for an API key), who becomes a
    /// converted list's owner when nothing else names one.
    async fn update_list(
        &self,
        id: &str,
        body: Value,
        skip_refresh: bool,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `DELETE /Plugins/SmartLists/{id}?deleteJellyfinList=`
    /// (`DeleteSmartList`).
    async fn delete_list(
        &self,
        id: &str,
        delete_jellyfin_list: bool,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/fields` (`GetAvailableFields`).
    async fn fields(&self) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/users` (`GetUsers`).
    async fn users(&self) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/currentuser` (`GetCurrentUser`); `caller` is
    /// the signed-in user, none for an API key.
    async fn current_user(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/libraries` (`GetLibraries`).
    async fn libraries(&self) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/{id}/enable` (`EnableSmartList`).
    async fn enable_list(&self, id: &str) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/{id}/disable` (`DisableSmartList`).
    async fn disable_list(&self, id: &str) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/{id}/refresh` (`TriggerSingleListRefresh`).
    async fn refresh_list(&self, id: &str) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/refresh` (`TriggerRefresh`): every playlist.
    async fn refresh_all(&self) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/refresh-direct` (`RefreshAllPlaylistsDirect`):
    /// every list.
    async fn refresh_direct(&self) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/Status` (`GetRefreshStatus`).
    async fn refresh_status(&self) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/Status/History` (`GetRefreshHistory`).
    async fn refresh_history(&self) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/Status/Ongoing` (`GetOngoingOperations`).
    async fn ongoing_operations(&self) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/Timer/Status` (`GetScheduleTimerStatus`).
    async fn timer_status(&self) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/Timer/Restart` (`RestartScheduleTimer`).
    async fn restart_timer(&self) -> Result<SmartListsReply, ServiceError>;

    // ---- `UserPagesController` and `UserSmartListController` ----
    //
    // `caller` is the signed-in user, none for an API key. Each user action
    // answers its own reply when `RequireUserPageAccessAttribute` refuses the
    // caller (`401` without a user, `403` while the user page is off for
    // them); a body that does not bind is refused before that, as ASP.NET's
    // model-state filter runs first.

    /// `GET /Plugins/SmartLists/Pages/UserPlaylists`
    /// (`GetUserPlaylistsPage`): the user page, or the page saying it is off.
    async fn user_page(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/User` and `GET /Plugins/SmartLists/User/Playlists`
    /// (`GetUserPlaylistsBase`, `GetUserPlaylists`): the caller's lists.
    async fn user_lists(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/User/{id}` (`GetSmartList`).
    async fn user_get_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/User` (`CreateUserSmartList`): `body` is the
    /// request's JSON, `None` for an empty body.
    async fn user_create_list(
        &self,
        caller: Option<Uuid>,
        body: Option<Value>,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/User/Playlists` (`CreateUserPlaylist`).
    async fn user_create_playlist(
        &self,
        caller: Option<Uuid>,
        body: Value,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/User/Fields` (`GetFields`).
    async fn user_fields(&self, caller: Option<Uuid>) -> Result<SmartListsReply, ServiceError>;

    /// `GET /Plugins/SmartLists/User/Capabilities` (`GetUserCapabilities`).
    async fn user_capabilities(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/User/refresh-direct` (`RefreshUserLists`).
    async fn user_refresh_all(&self, caller: Option<Uuid>)
    -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/User/{id}/enable` (`EnableSmartList`).
    async fn user_enable_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/User/{id}/disable` (`DisableSmartList`).
    async fn user_disable_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `PUT /Plugins/SmartLists/User/{id}` (`UpdateSmartList`).
    async fn user_update_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
        body: Value,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `DELETE /Plugins/SmartLists/User/{id}?deleteJellyfinList=`
    /// (`DeleteSmartList`).
    async fn user_delete_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
        delete_jellyfin_list: bool,
    ) -> Result<SmartListsReply, ServiceError>;

    /// `POST /Plugins/SmartLists/User/{id}/refresh` (`RefreshSmartList`).
    async fn user_refresh_list(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError>;
}

fn _assert_object_safe(_: &dyn SmartListsApi) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_not_found_is_a_factory_problem() {
        let reply = SmartListsReply::not_found();
        assert_eq!(reply.status, 404);
        assert_eq!(
            reply.body,
            SmartListsBody::Problem(SmartListsProblem {
                title: None,
                detail: None,
                from_factory: true,
            })
        );
    }

    #[test]
    fn an_actions_own_problem_carries_its_title_and_no_trace() {
        let problem = SmartListsProblem::new("Validation Error", "Playlist name is required");
        assert_eq!(problem.title.as_deref(), Some("Validation Error"));
        assert_eq!(problem.detail.as_deref(), Some("Playlist name is required"));
        assert!(!problem.from_factory);
    }

    #[test]
    fn the_constructors_set_status_and_shape() {
        assert_eq!(SmartListsReply::no_content().status, 204);
        assert_eq!(SmartListsReply::no_content().body, SmartListsBody::Empty);
        let text = SmartListsReply::text(400, "Invalid list ID format");
        assert_eq!(
            text.body,
            SmartListsBody::Text("Invalid list ID format".to_owned())
        );
        let ok = SmartListsReply::ok(serde_json::json!([]));
        assert_eq!(ok.status, 200);
        assert!(ok.location.is_none());
    }
}
