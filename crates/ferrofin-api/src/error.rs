//! The HTTP error type — maps every failure onto a status and Jellyfin's body.
//!
//! Every handler returns `Result<_, ApiError>`; [`ApiError`]'s [`IntoResponse`]
//! does the mapping. The service layer speaks [`ServiceError`] (from
//! `ferrofin-traits`), which folds in via [`From`] so handlers can use `?`
//! directly on trait-method results.
//!
//! Jellyfin's error bodies are not uniform: the body follows how the C# fails,
//! so the variant to return is the one that names what the C# does there
//! (each shape measured on Jellyfin 12.4):
//!
//! | C# | body | variant |
//! |---|---|---|
//! | `throw`, by the controller or below it | `text/plain` [`ERROR_BODY`] | [`ApiError::Service`] |
//! | `NotFound()`, `BadRequest()`, `Unauthorized()` | a `ProblemDetails` document | [`ApiError::Problem`] |
//! | a value the model binder refuses | a `ValidationProblemDetails` document | [`ApiError::Invalid`] |
//! | `NotFound("…")`, `StatusCode(403, "…")`, … | the message, a JSON string | [`ApiError::NotFound`], [`ApiError::Forbidden`], … |
//! | no valid token, or the policy's `403` and `Forbid()` | empty | [`ApiError::Unauthenticated`], [`ApiError::Denied`] |
//! | no action for the path | empty | [`ApiError::NoRoute`] |
//!
//! A message in the JSON-string variants reaches the client: keep it free of
//! internals. The text of a [`ServiceError`] never does, but for a `503`'s,
//! which says what is full or shutting down. A text that is too long for one of
//! PostgreSQL's indexes is refused in words of Ferrofin's own.

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrofin_traits::error::ServiceError;
use thiserror::Error;

use crate::extract::ProblemDetails;
use crate::panic_boundary::ERROR_BODY;

/// The error returned by every `ferrofin-api` handler.
///
/// Each variant maps to one HTTP status and one body shape via
/// [`IntoResponse`]; the [module docs](self) say which C# construct each one
/// ports. Most failures arrive as a [`ServiceError`] from a manager trait and
/// are carried in [`ApiError::Service`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ApiError {
    /// A failure surfaced from a `ferrofin-traits` service/manager method, or
    /// one a handler raises where the C# throws. Its [`ServiceError`] variant
    /// selects the status, and the body is upstream's `ExceptionMiddleware`'s.
    #[error(transparent)]
    Service(#[from] ServiceError),

    /// The route exists in the contract but has no ported handler yet → `501`.
    /// Returned by the shared `not_implemented` handler.
    #[error("not implemented")]
    NotImplemented,

    /// `Unauthorized("…")` → `401`: the caller is known, the operation is
    /// refused. A request without a valid token is
    /// [`Unauthenticated`](Self::Unauthenticated).
    #[error("unauthorized: {0}")]
    Unauthorized(String),

    /// `NotFound("…")` → `404`.
    #[error("not found: {0}")]
    NotFound(String),

    /// `BadRequest("…")` → `400`.
    #[error("bad request: {0}")]
    BadRequest(String),

    /// `Conflict("…")` → `409` (e.g. renaming a library to a name that already
    /// exists).
    #[error("conflict: {0}")]
    Conflict(String),

    /// `StatusCode(403, "…")` → `403` (e.g. updating another user without
    /// elevation, disabling the last admin). `Forbid()` is
    /// [`Denied`](Self::Denied).
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// The operation cannot run right now because a conflicting one already is
    /// → `503`. The contract documents this for `POST /Backup/Create`, which is
    /// serialized (two creates in the same second would write the same archive
    /// path, and each writes a database-sized snapshot) and refused while a
    /// library scan runs.
    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),

    /// An ASP.NET **parameterless** action result — `NotFound()`,
    /// `BadRequest()` — whose body ASP.NET fills in from
    /// `ApiBehaviorOptions.ClientErrorMapping`: an RFC 9110 `ProblemDetails`
    /// document with the per-request `traceId`, and no message.
    #[error("{0}")]
    Problem(ProblemStatus),

    /// A request value the C# model binder refuses → `400` with the
    /// `ValidationProblemDetails` naming it. The extractors answer most of
    /// these themselves; this is for a value a handler parses.
    #[error("invalid request: {0:?}")]
    Invalid(ProblemDetails),

    /// ASP.NET's authentication challenge → an empty `401`. Carries why, for
    /// the log.
    #[error("unauthenticated: {0}")]
    Unauthenticated(&'static str),

    /// An authorization policy the caller fails, or the controllers'
    /// `Forbid()` → an empty `403`. Carries why, for the log.
    #[error("denied: {0}")]
    Denied(&'static str),

    /// A path upstream has no action for (its route template does not match,
    /// or its controller's plugin is not there) → an empty `404`. Carries what
    /// is missing, for the log.
    #[error("no route: {0}")]
    NoRoute(&'static str),
}

impl From<ProblemStatus> for ApiError {
    fn from(status: ProblemStatus) -> Self {
        Self::Problem(status)
    }
}

impl From<ProblemDetails> for ApiError {
    fn from(problem: ProblemDetails) -> Self {
        Self::Invalid(problem)
    }
}

/// The statuses [`ApiError::Problem`] can carry, each with the `type` and
/// `title` ASP.NET's `ClientErrorMapping` writes for it.
///
/// A closed enum rather than a bare [`StatusCode`] so a caller cannot ask for a
/// ProblemDetails body on a status whose upstream wording has not been checked
/// against a live server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProblemStatus {
    /// `400` — `BadRequest()`. Verified live against Jellyfin 12.4.
    BadRequest,
    /// `401` — `Unauthorized()`. Verified live against Jellyfin 12.4.
    Unauthorized,
    /// `404` — `NotFound()`. Verified live against Jellyfin 10.11.8 and 12.4.
    NotFound,
    /// `500` — `Problem("…", statusCode: 500)`, with its `detail`. The handler
    /// that catches the failure logs it: the detail cannot say what it was.
    InternalServerError(&'static str),
}

impl ProblemStatus {
    /// The HTTP status.
    #[must_use]
    pub fn status(self) -> StatusCode {
        match self {
            Self::BadRequest => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::InternalServerError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The `type` URI ASP.NET writes — an RFC 9110 section link.
    #[must_use]
    pub fn type_uri(self) -> &'static str {
        match self {
            Self::BadRequest => "https://tools.ietf.org/html/rfc9110#section-15.5.1",
            Self::Unauthorized => "https://tools.ietf.org/html/rfc9110#section-15.5.2",
            Self::NotFound => "https://tools.ietf.org/html/rfc9110#section-15.5.5",
            Self::InternalServerError(_) => "https://tools.ietf.org/html/rfc9110#section-15.6.1",
        }
    }

    /// The `title` ASP.NET writes for the status.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::BadRequest => "Bad Request",
            Self::Unauthorized => "Unauthorized",
            Self::NotFound => "Not Found",
            Self::InternalServerError(_) => "An error occurred while processing your request.",
        }
    }
}

impl std::fmt::Display for ProblemStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.title())
    }
}

impl ApiError {
    /// The HTTP status this error maps to.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Service(ServiceError::NotFound(_)) | Self::NotFound(_) | Self::NoRoute(_) => {
                StatusCode::NOT_FOUND
            }
            Self::Service(ServiceError::Unauthorized(_))
            | Self::Unauthorized(_)
            | Self::Unauthenticated(_) => StatusCode::UNAUTHORIZED,
            Self::Service(ServiceError::InvalidInput(_))
            | Self::BadRequest(_)
            | Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Service(ServiceError::Conflict(_)) | Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Service(ServiceError::Forbidden(_)) | Self::Forbidden(_) | Self::Denied(_) => {
                StatusCode::FORBIDDEN
            }
            Self::Service(ServiceError::Unavailable(_) | ServiceError::Busy { .. })
            | Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            // PostgreSQL's limit on a text of the request or one made from it; a
            // scan leaves such a text out (`ferrofin_providers::long_text`).
            Self::Service(ServiceError::Db(err)) if err.is_too_long_for_an_index() => {
                StatusCode::BAD_REQUEST
            }
            Self::NotImplemented => StatusCode::NOT_IMPLEMENTED,
            Self::Problem(p) => p.status(),
            // `Db`/`Backend` (and any future non-exhaustive variant) are internal
            // failures the client cannot act on; upstream's exception
            // middleware has no other status for `Cancelled`.
            Self::Service(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl ApiError {
    /// A failure whose `404` upstream answers with a parameterless
    /// `NotFound()`, not a throw; any other stays the throw it is.
    pub(crate) fn with_problem(error: impl Into<Self>) -> Self {
        match error.into() {
            Self::Service(ServiceError::NotFound(_)) => Self::Problem(ProblemStatus::NotFound),
            error => error,
        }
    }

    /// A disabled plugin's refusal: its controller, and so its route, is gone.
    pub(crate) fn plugin_gone(error: ServiceError) -> Self {
        match error {
            ServiceError::NotFound(_) => Self::NoRoute("the plugin is disabled"),
            error => Self::Service(error),
        }
    }

    /// A failure whose reason is the answer's message: the controller answers
    /// with it (`NotFound(e.Message)`), or it is Ferrofin's own refusal and
    /// says what to do. For a service whose `4xx` messages name no internals.
    pub(crate) fn with_message(error: ServiceError) -> Self {
        match error {
            ServiceError::NotFound(text) => Self::NotFound(text),
            ServiceError::InvalidInput(text) => Self::BadRequest(text),
            ServiceError::Unauthorized(text) => Self::Unauthorized(text),
            ServiceError::Forbidden(text) => Self::Forbidden(text),
            ServiceError::Conflict(text) => Self::Conflict(text),
            error => Self::Service(error),
        }
    }
}

/// Marks a response whose producer has already logged its failure, or kept it
/// below `error` on purpose, so the request span does not log it again (LOGGING.md §2).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FailureLogged;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = self.respond();
        if response.status().is_server_error() {
            response.extensions_mut().insert(FailureLogged);
        }
        response
    }
}

/// A message as an action result carries it: a JSON string, escaped as
/// `System.Text.Json` escapes it.
pub(crate) fn message(status: StatusCode, text: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        ferrofin_util::dotnet_json::string(text),
    )
        .into_response()
}

impl ApiError {
    /// Logs a 5xx once and builds the response.
    fn respond(self) -> Response {
        let status = self.status();
        // The detail of a 5xx goes to the log, never to the client: it can
        // name internals.
        if let Self::Service(ServiceError::Unavailable(_) | ServiceError::Busy { .. }) = self {
            // Load shedding, not a failure. Its volume follows the request
            // rate (an anonymous flood), so it is debug, not error.
            tracing::debug!(error = %self, "request shed");
        } else if status.is_server_error()
            // Logged already: by the service that stopped it, or the handler.
            && !matches!(self, Self::Service(ServiceError::Cancelled(_)) | Self::Problem(_))
        {
            tracing::error!(error = %self, "handler failed");
        } else if matches!(
            self,
            Self::Service(_) | Self::Unauthenticated(_) | Self::Denied(_) | Self::NoRoute(_)
        ) {
            // The body of these does not say why.
            tracing::debug!(%status, error = %self, "request refused");
        }
        match self {
            Self::Service(ServiceError::Busy {
                message: text,
                retry_after_secs,
            }) => (
                [(header::RETRY_AFTER, retry_after_secs.to_string())],
                message(status, &text),
            )
                .into_response(),
            Self::Service(ServiceError::Unavailable(text))
            | Self::Unauthorized(text)
            | Self::NotFound(text)
            | Self::BadRequest(text)
            | Self::Conflict(text)
            | Self::Forbidden(text)
            | Self::ServiceUnavailable(text) => message(status, &text),
            // Ferrofin's own refusal, so it says why. The error's text, with the
            // index and the item's file, is for the log.
            Self::Service(ServiceError::Db(err)) if err.is_too_long_for_an_index() => {
                message(status, "a text is too long for the database to store")
            }
            Self::NotImplemented => message(status, "not implemented"),
            Self::Service(_) => {
                (status, [(header::CONTENT_TYPE, "text/plain")], ERROR_BODY).into_response()
            }
            Self::Problem(problem) => ProblemDetails {
                type_: problem.type_uri(),
                title: problem.title(),
                status: status.as_u16(),
                detail: match problem {
                    ProblemStatus::InternalServerError(detail) => Some(detail),
                    _ => None,
                },
                errors: None,
            }
            .into_response(),
            Self::Invalid(problem) => problem.into_response(),
            Self::Unauthenticated(_) | Self::Denied(_) | Self::NoRoute(_) => status.into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiError, ProblemStatus, StatusCode, header};
    use axum::response::IntoResponse;
    use ferrofin_traits::error::ServiceError;

    /// Every body Jellyfin answers a failure with, by how its C# fails: the
    /// status, the content type and the bytes, as measured on Jellyfin 12.4.
    #[rstest::rstest]
    #[case::throw(ServiceError::not_found("item 7").into(), 404, Some("text/plain"), "Error processing request.")]
    #[case::throw_400(ServiceError::invalid_input("Guid can't be empty").into(), 400, Some("text/plain"), "Error processing request.")]
    #[case::throw_401(ServiceError::unauthorized("bad password").into(), 401, Some("text/plain"), "Error processing request.")]
    #[case::throw_403(ServiceError::Forbidden("remote access".into()).into(), 403, Some("text/plain"), "Error processing request.")]
    #[case::throw_500(ServiceError::backend("no such table: x").into(), 500, Some("text/plain"), "Error processing request.")]
    #[case::not_found_message(ApiError::NotFound("User not found".into()), 404, Some("application/json; charset=utf-8"), r#""User not found""#)]
    #[case::bad_request_message(ApiError::BadRequest("a 'quote'".into()), 400, Some("application/json; charset=utf-8"), r#""a \u0027quote\u0027""#)]
    #[case::unauthorized_message(ApiError::Unauthorized("Unauthorized access".into()), 401, Some("application/json; charset=utf-8"), r#""Unauthorized access""#)]
    #[case::forbidden_message(ApiError::Forbidden("User update not allowed.".into()), 403, Some("application/json; charset=utf-8"), r#""User update not allowed.""#)]
    #[case::conflict_message(ApiError::Conflict("taken".into()), 409, Some("application/json; charset=utf-8"), r#""taken""#)]
    #[case::unavailable(ServiceError::unavailable("shutting down").into(), 503, Some("application/json; charset=utf-8"), r#""shutting down""#)]
    #[case::unavailable_message(ApiError::ServiceUnavailable("a backup is running".into()), 503, Some("application/json; charset=utf-8"), r#""a backup is running""#)]
    #[case::busy(ServiceError::busy("at the limit", 10).into(), 503, Some("application/json; charset=utf-8"), r#""at the limit""#)]
    #[case::not_implemented(
        ApiError::NotImplemented,
        501,
        Some("application/json; charset=utf-8"),
        r#""not implemented""#
    )]
    #[case::challenge(ApiError::Unauthenticated("no token"), 401, None, "")]
    #[case::forbid(ApiError::Denied("not an administrator"), 403, None, "")]
    #[case::no_route(ApiError::NoRoute("stream.{container}"), 404, None, "")]
    #[tokio::test]
    async fn each_failure_has_upstreams_body(
        #[case] error: ApiError,
        #[case] status: u16,
        #[case] content_type: Option<&str>,
        #[case] body: &str,
    ) {
        let response = error.into_response();
        assert_eq!(response.status().as_u16(), status);
        let sent = response.headers().get(header::CONTENT_TYPE);
        assert_eq!(sent.map(|v| v.to_str().unwrap()), content_type);
        // The request span must not log a failure this has logged.
        let logged = response.extensions().get::<super::FailureLogged>();
        assert_eq!(logged.is_some(), status >= 500);
        let sent = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(sent, body);
    }

    /// The parameterless results and the binder's refusal: the documents
    /// ASP.NET writes, their per-request `traceId` checked for shape.
    #[rstest::rstest]
    #[case::not_found(ProblemStatus::NotFound.into(), serde_json::json!({
        "type": "https://tools.ietf.org/html/rfc9110#section-15.5.5", "title": "Not Found", "status": 404,
    }))]
    #[case::bad_request(ProblemStatus::BadRequest.into(), serde_json::json!({
        "type": "https://tools.ietf.org/html/rfc9110#section-15.5.1", "title": "Bad Request", "status": 400,
    }))]
    #[case::unauthorized(ProblemStatus::Unauthorized.into(), serde_json::json!({
        "type": "https://tools.ietf.org/html/rfc9110#section-15.5.2", "title": "Unauthorized", "status": 401,
    }))]
    #[case::detail(ProblemStatus::InternalServerError("It failed.").into(), serde_json::json!({
        "type": "https://tools.ietf.org/html/rfc9110#section-15.6.1",
        "title": "An error occurred while processing your request.", "status": 500, "detail": "It failed.",
    }))]
    #[case::binder(crate::query::invalid_value("year", "x").into(), serde_json::json!({
        "type": "https://tools.ietf.org/html/rfc9110#section-15.5.1",
        "title": "One or more validation errors occurred.", "status": 400,
        "errors": {"year": ["The value 'x' is not valid."]},
    }))]
    #[tokio::test]
    async fn problem_renders_aspnet_problem_details(
        #[case] error: ApiError,
        #[case] document: serde_json::Value,
    ) {
        let response = error.into_response();
        assert_eq!(response.status().as_u16(), document["status"]);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/json; charset=utf-8"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(crate::test_support::without_trace_id(body), document);
    }

    /// `Retry-After` is for the refusal that names a wait, not any 503.
    #[test]
    fn only_a_busy_503_says_when_to_come_back() {
        let busy = ApiError::from(ServiceError::busy("x", 10)).into_response();
        assert_eq!(busy.headers()[header::RETRY_AFTER], "10");
        let response = ApiError::from(ServiceError::unavailable("x")).into_response();
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
    }

    /// Upstream catches some throws and answers with the reason or with
    /// `NotFound()`; a failure it does not catch keeps the middleware's text.
    #[test]
    fn a_caught_failure_answers_as_its_controller_does() {
        let missing = || ServiceError::not_found("Unknown secret");
        assert!(matches!(
            ApiError::with_problem(missing()),
            ApiError::Problem(ProblemStatus::NotFound)
        ));
        assert!(matches!(
            ApiError::plugin_gone(missing()),
            ApiError::NoRoute(_)
        ));
        assert!(
            matches!(ApiError::with_message(missing()), ApiError::NotFound(m) if m == "Unknown secret")
        );
        for catch in [
            ApiError::with_problem as fn(ServiceError) -> ApiError,
            ApiError::plugin_gone,
            ApiError::with_message,
        ] {
            let error = catch(ServiceError::backend("disk"));
            assert!(matches!(error, ApiError::Service(ServiceError::Backend(_))));
        }
        for (error, status) in [
            (ServiceError::invalid_input("x"), StatusCode::BAD_REQUEST),
            (ServiceError::unauthorized("x"), StatusCode::UNAUTHORIZED),
            (ServiceError::Forbidden("x".into()), StatusCode::FORBIDDEN),
            (ServiceError::conflict("x"), StatusCode::CONFLICT),
        ] {
            let error = ApiError::with_message(error);
            assert_eq!(error.status(), status);
            assert!(!matches!(error, ApiError::Service(_)), "{error:?}");
        }
    }
}
