//! The request-body binder — Ferrofin's port of ASP.NET's `[ApiController]`
//! model-binding rejection.
//!
//! Every Jellyfin controller derives from `BaseJellyfinApiController`, which
//! carries `[ApiController]` (v10.11.8 Jellyfin.Api/BaseJellyfinApiController.cs:12-18).
//! That attribute installs the automatic model-state filter, and the repository
//! customises nothing — `git grep -n "InvalidModelStateResponseFactory|
//! SuppressModelStateInvalidFilter|ValidationProblemDetails" v10.11.8 -- '*.cs'`
//! returns no matches — so a body the binder cannot read is answered with the
//! framework default: **400** and a `ValidationProblemDetails` document as
//! `application/json; charset=utf-8`.
//!
//! `axum::Json`'s own rejection is **422** with a `text/plain` body, so every
//! body-taking route in the server diverged from the contract in the same way.
//! It is fixed here as a class, once, rather than per route: [`JsonBody`]
//! replaces `axum::Json` in extractor position everywhere (`Json` stays the
//! *response* type), [`JsonSeqBody`] is its variant for the two operations whose
//! body is a JSON array, and [`JsonValueBody`] the one for the operation that
//! binds `[FromBody] JsonDocument` and therefore takes any JSON kind.
//!
//! Two behaviours beyond the status matter, and both were measured against a
//! live Jellyfin 10.11.8:
//!
//! * **A wrong (or missing) content type is 415**, also as a problem document —
//!   `{"type":"…#section-15.5.16","title":"Unsupported Media Type","status":415,"traceId":"00-…"}`
//!   — except on an OPTIONAL body with nothing in it, where ASP.NET never
//!   selects a formatter at all and simply binds null.
//! * **The top-level JSON kind is checked.** `System.Text.Json` refuses to bind
//!   a sequence to an object DTO, so `[]` and `["StartDate"]` are 400. Serde's
//!   derived `Deserialize` accepts a sequence positionally, so before this
//!   extractor Ferrofin answered `POST /LiveTv/Programs` with `[]` **200 and the
//!   whole guide** — a malformed body silently accepted as a valid one, which is
//!   the more dangerous half of the divergence.
//!
//! * **Member names bind ignoring case**, as ASP.NET's MVC JSON options do
//!   (`PropertyNameCaseInsensitive`, inherited from `JsonSerializerDefaults.Web`
//!   and never overridden by Jellyfin): a body is parsed into a `doc::Doc`,
//!   which folds struct member names and resolves duplicates the way
//!   `System.Text.Json` does. Sonarr's and Radarr's camelCase
//!   `/Library/Media/Updated` webhook bound to nothing before it.
//!
//! * **A body past the route's limit is 413.** Every route reads at most
//!   axum's 2 MiB default, except the uploads and the administrator's plugin
//!   configuration save, which read more (`MAX_UPLOAD_BODY_BYTES`, through
//!   `upload_body_limit`), and the sign-in, password, setup and Single Sign-On
//!   routes, which read a body before they know the caller and read less of it
//!   (`MAX_ANONYMOUS_BODY_BYTES`, through `anonymous_body_limit`). Jellyfin's
//!   `ExceptionMiddleware` answers Kestrel's "request body too large" with a
//!   plain-text 500 (it maps no `BadHttpRequestException`); Ferrofin keeps the
//!   `413` the condition is, never the binder's 400 claiming the body is
//!   required.
//!
//! * **A body of too many values is 400**, as one nested too deep is: the tree
//!   costs far more than its text, so `doc` bounds the values it builds.
//!
//! * **The body parameter is named.** Beside the complaint, ASP.NET files an
//!   entry under the action's C# `[FromBody]` parameter name
//!   (`"forgotPasswordRequest": ["The forgotPasswordRequest field is
//!   required."]`), and none for a nullable one. The names come from the
//!   generated per-route table `query/body.json`, looked up by the matched
//!   route.
//!
//! What is deliberately NOT reproduced is a body complaint's text, which
//! carries .NET type names (`Jellyfin.Data.Enums.ItemSortBy`). The status, the
//! content type, the document's shape (`traceId` included, from `trace_id`) and
//! the parameter's entry are the contract; the complaint is Ferrofin's own
//! diagnostic.

pub use crate::query::{Query, QueryParameters, QueryRejection};

use std::collections::BTreeMap;
use std::marker::PhantomData;

use axum::body::Bytes;
use axum::extract::path::ErrorKind;
use axum::extract::rejection::{BytesRejection, PathRejection};
use axum::extract::{
    DefaultBodyLimit, FromRequest, FromRequestParts, MatchedPath, OptionalFromRequest,
    RawPathParams, Request,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrofin_traits::error::ServiceError;
use serde::de::DeserializeOwned;

use self::doc::Doc;
use crate::error::ApiError;

#[cfg(test)]
pub(crate) mod contract_numbers;
mod doc;

/// The largest request body an upload route reads, in bytes: Kestrel's default
/// `MaxRequestBodySize`, which Jellyfin never lowers on its image,
/// splashscreen, subtitle and lyric uploads or on the administrator's plugin
/// configuration save (the only `[RequestSizeLimit]` in the tree is
/// `ClientLogController`'s). Every other route keeps axum's 2 MiB default or
/// takes less ([`MAX_ANONYMOUS_BODY_BYTES`]).
///
/// Candidate server setting; it ships as this constant (owner, 2026-10-24).
pub(crate) const MAX_UPLOAD_BODY_BYTES: usize = 30_000_000;

/// The body limit an upload route carries in place of axum's 2 MiB default.
/// Layer it on the upload handler alone (`post(handler.layer(…))`); the
/// route's auth extractors still run before the body is read.
pub(crate) fn upload_body_limit() -> DefaultBodyLimit {
    DefaultBodyLimit::max(MAX_UPLOAD_BODY_BYTES)
}

/// The largest body, in bytes, of a request to the sign-in, password recovery,
/// setup wizard and Single Sign-On routes, which read it before they know the
/// caller. With axum's 2 MiB default, anyone could make the server hold that
/// much and build its tree. A client sends under 1 KiB there (a name and
/// password, a recovery PIN, a Quick Connect secret, one step of the wizard),
/// and typically a few KiB for an identity provider's settings. Ferrofin's own
/// number (owner, 2026-12-23), not a setting: Jellyfin reads 30,000,000 bytes on
/// those of the routes it has.
const MAX_ANONYMOUS_BODY_BYTES: usize = 64 * 1024;

/// The body limit those routes carry in place of axum's 2 MiB default. Layer it
/// on the handler alone, as [`upload_body_limit`].
pub(crate) fn anonymous_body_limit() -> DefaultBodyLimit {
    DefaultBodyLimit::max(MAX_ANONYMOUS_BODY_BYTES)
}

/// The `type` URI ASP.NET stamps on a validation failure.
const VALIDATION_TYPE: &str = "https://tools.ietf.org/html/rfc9110#section-15.5.1";
/// The `type` URI ASP.NET stamps on an unsupported media type.
const UNSUPPORTED_MEDIA_TYPE_TYPE: &str = "https://tools.ietf.org/html/rfc9110#section-15.5.16";
/// The RFC 9110 `type` URI of a body past the route's limit.
const PAYLOAD_TOO_LARGE_TYPE: &str = "https://tools.ietf.org/html/rfc9110#section-15.5.14";
/// The `title` of a validation failure, verbatim from ASP.NET.
const VALIDATION_TITLE: &str = "One or more validation errors occurred.";

/// The message ASP.NET uses for an absent (or JSON `null`) body.
const NON_EMPTY_REQUIRED: &str = "A non-empty request body is required.";

/// A `ProblemDetails` document — the body ASP.NET's model binder returns when it
/// cannot bind a request — written as `System.Text.Json` writes it
/// ([`Self::to_json`]).
#[derive(Debug)]
pub struct ProblemDetails {
    /// The problem-type URI.
    pub type_: &'static str,
    /// The human-readable summary.
    pub title: &'static str,
    /// The HTTP status, repeated in the document as ASP.NET repeats it.
    pub status: u16,
    /// What went wrong, for a controller that says (`Problem("…")`).
    pub detail: Option<&'static str>,
    /// The per-member complaints, keyed the way `ValidationProblemDetails` keys
    /// them. Omitted entirely on a 413 or a 415, which carry none.
    pub errors: Option<BTreeMap<String, Vec<String>>>,
}

impl ProblemDetails {
    /// A 415: the request's content type is not one the JSON binder reads.
    #[must_use]
    pub fn unsupported_media_type() -> Self {
        Self {
            type_: UNSUPPORTED_MEDIA_TYPE_TYPE,
            title: "Unsupported Media Type",
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE.as_u16(),
            detail: None,
            errors: None,
        }
    }

    /// A 413: the body is larger than the route reads.
    #[must_use]
    pub fn payload_too_large() -> Self {
        Self {
            type_: PAYLOAD_TOO_LARGE_TYPE,
            title: "Payload Too Large",
            status: StatusCode::PAYLOAD_TOO_LARGE.as_u16(),
            detail: None,
            errors: None,
        }
    }

    /// A 400 naming one failing member: `key` is the `errors` dictionary key
    /// (`""` for the body as a whole, `$…` for a JSON path) and `message` the
    /// complaint. The body extractors add the parameter's own entry
    /// (`naming`).
    #[must_use]
    pub fn validation(key: &str, message: impl Into<String>) -> Self {
        Self::member_validation(key, message)
    }

    /// A 400 naming one member of a body that bound but failed a validation
    /// attribute (`[StringLength]`, …): ASP.NET keys it by the member name
    /// alone, with no parameter entry, because the parameter itself bound.
    #[must_use]
    pub fn member_validation(member: &str, message: impl Into<String>) -> Self {
        let mut errors = BTreeMap::new();
        errors.insert(member.to_owned(), vec![message.into()]);
        Self {
            type_: VALIDATION_TYPE,
            title: VALIDATION_TITLE,
            status: StatusCode::BAD_REQUEST.as_u16(),
            detail: None,
            errors: Some(errors),
        }
    }

    /// [`Self::member_validation`] for every `(member, message)` that failed,
    /// as ASP.NET reports all of a body's failing members in one `400`;
    /// `None` when there are none.
    #[must_use]
    pub fn members_validation(
        failures: impl IntoIterator<Item = (String, String)>,
    ) -> Option<Self> {
        let errors: BTreeMap<String, Vec<String>> = failures
            .into_iter()
            .map(|(member, message)| (member, vec![message]))
            .collect();
        (!errors.is_empty()).then(|| Self {
            type_: VALIDATION_TYPE,
            title: VALIDATION_TITLE,
            status: StatusCode::BAD_REQUEST.as_u16(),
            detail: None,
            errors: Some(errors),
        })
    }

    /// A 400 for a body that leaves out a C# `required` member of `type_name`
    /// (the DTO's full name, `Jellyfin.Api.Models.…`). System.Text.Json refuses
    /// such a body while deserializing, before any validation attribute runs,
    /// so the complaint is keyed `$`.
    #[must_use]
    pub fn missing_required_member(type_name: &str, member: &str) -> Self {
        Self::validation(
            "$",
            format!(
                "JSON deserialization for type '{type_name}' was missing required properties \
                 including: '{member}'."
            ),
        )
    }

    /// The rejection for an absent, empty or `null` body.
    #[must_use]
    fn empty_body() -> Self {
        Self::validation("", NON_EMPTY_REQUIRED)
    }

    /// The document as ASP.NET writes it: members in `ProblemDetails`' order,
    /// `errors` keys in [`model_state_order`], every string escaped by
    /// `System.Text.Json`'s default encoder (`'` is `\u0027`), and the
    /// request's `trace_id` last, so the bytes match Jellyfin's but for that
    /// id's value (measured on Jellyfin 12.4).
    #[must_use]
    pub fn to_json(&self) -> String {
        use ferrofin_util::dotnet_json::string;
        let mut out = format!(
            r#"{{"type":{},"title":{},"status":{}"#,
            string(self.type_),
            string(self.title),
            self.status
        );
        if let Some(detail) = self.detail {
            out.push_str(r#","detail":"#);
            out.push_str(&string(detail));
        }
        if let Some(errors) = &self.errors {
            let mut members: Vec<_> = errors.iter().collect();
            members.sort_by(|a, b| model_state_order(a.0, b.0));
            let members: Vec<String> = members
                .into_iter()
                .map(|(key, messages)| {
                    let messages: Vec<String> = messages.iter().map(|m| string(m)).collect();
                    format!("{}:[{}]", string(key), messages.join(","))
                })
                .collect();
            out.push_str(r#","errors":{"#);
            out.push_str(&members.join(","));
            out.push('}');
        }
        out.push_str(r#","traceId":"#);
        out.push_str(&string(&trace_id()));
        out.push('}');
        out
    }

    /// Adds the entry ASP.NET files under the body parameter that did not
    /// bind ([`body_parameter`]): nothing on a 413 or a 415, which carry no
    /// `errors`, or when the route names no parameter.
    #[must_use]
    fn naming(mut self, parameter: Option<(&str, &str)>) -> Self {
        if let (Some(errors), Some((name, message))) = (self.errors.as_mut(), parameter) {
            errors.insert(name.to_owned(), vec![message.to_owned()]);
        }
        self
    }
}

/// The `(key, message)` ASP.NET files under the action's `[FromBody]`
/// parameter when its body fails to bind, from the request's method and matched
/// route: `("forgotPasswordRequest", "The forgotPasswordRequest field is
/// required.")`. `None` when ASP.NET files no entry, and for a route neither
/// Jellyfin nor a ported plugin serves, rather than a name it does not have.
pub(crate) fn body_parameter(
    method: &Method,
    route: Option<&MatchedPath>,
) -> Option<(&'static str, &'static str)> {
    crate::query::body_parameter(method, route?.as_str())
}

/// The request's method and matched route, kept so a rejection can look up
/// its [`body_parameter`] without a lookup on every request that binds.
fn route_of(req: &Request) -> (Method, Option<MatchedPath>) {
    (
        req.method().clone(),
        req.extensions().get::<MatchedPath>().cloned(),
    )
}

/// A C# `[Required] public required string` body member as bound, before the
/// checks ASP.NET makes ahead of the action ([`Self::require`]). Declare the
/// field `#[serde(default)]`, so a member the body leaves out stays
/// [`Self::Missing`].
#[derive(Debug, Default)]
pub(crate) enum RequiredString {
    /// The body left the member out.
    #[default]
    Missing,
    /// The member as sent: `None` for `null`.
    Sent(Option<String>),
}

impl<'de> serde::Deserialize<'de> for RequiredString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<String>::deserialize(deserializer).map(Self::Sent)
    }
}

impl RequiredString {
    /// The value as sent, untrimmed, or the 400 ASP.NET answers instead.
    /// `type_name` is the DTO's full C# name, `member` the member's, and
    /// `parameter` yields the request's [`body_parameter`], asked only when
    /// the member was left out.
    ///
    /// - Left out: System.Text.Json refuses the body
    ///   ([`ProblemDetails::missing_required_member`]), so the parameter is
    ///   named too.
    /// - `null`, empty or whitespace (`string.IsNullOrWhiteSpace`): `[Required]`
    ///   refuses it, keyed by the member alone.
    pub(crate) fn require(
        self,
        type_name: &str,
        member: &str,
        parameter: impl FnOnce() -> Option<(&'static str, &'static str)>,
    ) -> Result<String, ProblemDetails> {
        self.sent(type_name, member, parameter)?
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| crate::query::missing_value(member))
    }

    /// [`Self::require`] for a member with the C# `required` keyword but no
    /// `[Required]`: only leaving it out is refused.
    pub(crate) fn sent(
        self,
        type_name: &str,
        member: &str,
        parameter: impl FnOnce() -> Option<(&'static str, &'static str)>,
    ) -> Result<Option<String>, ProblemDetails> {
        match self {
            Self::Missing => {
                Err(ProblemDetails::missing_required_member(type_name, member).naming(parameter()))
            }
            Self::Sent(value) => Ok(value),
        }
    }
}

/// ASP.NET's `traceId`, which `ProblemDetailsFactory` adds to every problem
/// document: `Activity.Current.Id`, the request's W3C trace context. That is
/// the request span's OpenTelemetry context while one is exported, and a new
/// random id (as an `Activity` without a parent takes) while not.
pub(crate) fn trace_id() -> String {
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    let context = tracing::Span::current().context();
    let span = context.span();
    let span = span.span_context();
    if span.is_valid() {
        format!(
            "00-{}-{}-{:02x}",
            span.trace_id(),
            span.span_id(),
            span.trace_flags().to_u8()
        )
    } else {
        format!(
            "00-{:032x}-{:016x}-00",
            rand::random::<u128>(),
            rand::random::<u64>()
        )
    }
}

/// The order ASP.NET's `ModelStateDictionary` enumerates its keys in, which
/// `ValidationProblemDetails` keeps: a tree of the keys' segments (split
/// before each `.` and `[`), each node's children ordered by length, then
/// ordinally ignoring case, a parent ahead of its children (measured on
/// Jellyfin 12.4: `limit`, `userId`, `searchTerm`, `startIndex`).
fn model_state_order(a: &str, b: &str) -> std::cmp::Ordering {
    /// The key's segments as `ModelStateDictionary.FindNext` cuts them: a
    /// `.` dropped, a `[` kept (`$[0].Name` is `$`, `[0]`, `Name`).
    fn segments(key: &str) -> impl Iterator<Item = &str> {
        let mut rest = key;
        std::iter::from_fn(move || {
            if rest.is_empty() {
                return None;
            }
            let end = rest
                .char_indices()
                .skip(1)
                .find(|&(_, c)| c == '.' || c == '[')
                .map_or(rest.len(), |(at, _)| at);
            let (segment, tail) = rest.split_at(end);
            rest = tail;
            Some(segment.strip_prefix('.').unwrap_or(segment))
        })
        // An empty segment adds no node.
        .filter(|segment| !segment.is_empty())
    }
    // Lengths in UTF-16 units, as .NET counts them; case folded as ASCII
    // (member names are).
    let key = |s: &str| (s.encode_utf16().count(), s.to_ascii_uppercase());
    segments(a).map(key).cmp(segments(b).map(key))
}

impl IntoResponse for ProblemDetails {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::BAD_REQUEST);
        // `application/json; charset=utf-8`, NOT `application/problem+json`:
        // measured against 10.11.8, whose `[Produces(MediaTypeNames.Application.Json, …)]`
        // on `BaseJellyfinApiController` decides the content type for the
        // filter's response too.
        (
            status,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            self.to_json(),
        )
            .into_response()
    }
}

/// Whether the request's content type is one the JSON binder accepts.
///
/// ASP.NET's `SystemTextJsonInputFormatter` claims `application/json`,
/// `text/json` and any `application/*+json`; anything else (including an absent
/// header) never reaches a formatter and is answered 415.
fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence == "application/json"
        || essence == "text/json"
        || (essence.starts_with("application/") && essence.ends_with("+json"))
}

/// The top-level JSON kind a DTO can be bound from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopLevel {
    /// A JSON object — every struct DTO.
    Object,
    /// A JSON array — the handful of operations whose body is a list.
    Array,
}

impl TopLevel {
    /// Whether `value` is the kind this binder will bind.
    fn accepts(self, value: &Doc) -> bool {
        match self {
            Self::Object => value.is_object(),
            Self::Array => value.is_array(),
        }
    }
}

/// Parses `bytes` into a [`Doc`], or `None` when the body says "nothing was
/// supplied" — empty, or the literal `null`.
///
/// Measured against 10.11.8: an optional body (`[FromBody] X? dto`) binds all
/// three of an absent body, an empty body and `null` to null and serves the
/// request 200; a REQUIRED one answers all three
/// "A non-empty request body is required.". So the two cases differ only in
/// what they do with this `None`. A blank body is not empty: the formatter
/// reads it and System.Text.Json refuses it, keyed `$`, on either kind
/// (measured on Jellyfin 12.4.0).
fn parse_doc(bytes: &[u8]) -> Result<Option<Doc>, ProblemDetails> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let doc: Doc = serde_json::from_slice(bytes)
        .map_err(|e| ProblemDetails::validation("$", e.to_string()))?;
    Ok((!doc.is_null()).then_some(doc))
}

/// Binds a parsed `doc` into `T`, rejecting exactly what `System.Text.Json`
/// rejects for the DTO's expected top-level kind.
fn bind_doc<T: DeserializeOwned>(doc: Doc, want: TopLevel) -> Result<T, ProblemDetails> {
    if !want.accepts(&doc) {
        return Err(ProblemDetails::validation(
            "$",
            "The JSON value could not be converted to the expected type.",
        ));
    }
    serde_path_to_error::deserialize(doc).map_err(member_error)
}

/// The 400 for a member the DTO's types cannot take, keyed by its JSON path.
fn member_error<E: std::fmt::Display>(e: serde_path_to_error::Error<E>) -> ProblemDetails {
    let path = e.path().to_string();
    // `$.Member`, `$[0].Member` — the JSON path ASP.NET keys the error by.
    let key = if path.is_empty() || path == "." {
        "$".to_owned()
    } else if path.starts_with('[') {
        format!("${path}")
    } else {
        format!("$.{path}")
    };
    ProblemDetails::validation(&key, e.into_inner().to_string())
}

/// Binds `bytes` into a REQUIRED `T`.
fn bind<T: DeserializeOwned>(bytes: &[u8], want: TopLevel) -> Result<T, ProblemDetails> {
    match parse_doc(bytes)? {
        Some(doc) => bind_doc(doc, want),
        None => Err(ProblemDetails::empty_body()),
    }
}

/// Binds a required JsonDocument without changing its property names or
/// number spelling. Named-configuration handlers bind its raw text separately
/// with JsonDefaults options after resolving the configuration's type. A
/// document too deep for MVC's options, or of too many values, is refused here:
/// the caller's 400, not the handler's 500.
fn bind_document<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProblemDetails> {
    if bytes.is_empty() {
        return Err(ProblemDetails::empty_body());
    }
    let raw: &serde_json::value::RawValue = serde_json::from_slice(bytes)
        .map_err(|e| ProblemDetails::validation("$", e.to_string()))?;
    if raw.get() == "null" {
        return Err(ProblemDetails::empty_body());
    }
    if let Err(e) = serde_json::from_str::<Doc>(raw.get())
        && doc::is_over_limit(&e)
    {
        return Err(ProblemDetails::validation("$", e.to_string()));
    }
    let mut reader = serde_json::Deserializer::from_str(raw.get());
    serde_path_to_error::deserialize(&mut reader).map_err(member_error)
}

/// The production MVC document deserializer, exposed to DTO regression tests.
#[cfg(test)]
pub(crate) fn deserialize_mvc<T: DeserializeOwned>(json: &str) -> Result<T, serde_json::Error> {
    let doc: Doc = serde_json::from_str(json)?;
    T::deserialize(doc)
}

/// Uses Jellyfin's JsonDefaults value converters with exact property names.
pub(crate) fn deserialize_defaults<T: DeserializeOwned>(
    json: &str,
) -> Result<T, serde_json::Error> {
    let doc: Doc<false> = serde_json::from_str(json)?;
    T::deserialize(doc)
}

/// Reads the body of a REQUIRED parameter.
///
/// A content type the JSON input formatter cannot read is 415 whatever the body
/// says — measured on `POST /LiveTv/Programs`, which answers 415 to
/// `text/plain`, to `application/x-www-form-urlencoded` with an empty body, and
/// to no content type at all. The gate runs BEFORE the body is buffered, so a
/// large non-JSON upload is refused without being read.
async fn read_required<S: Send + Sync>(req: Request, state: &S) -> Result<Bytes, ProblemDetails> {
    if !is_json_content_type(req.headers()) {
        return Err(ProblemDetails::unsupported_media_type());
    }
    Bytes::from_request(req, state)
        .await
        .map_err(|e| unreadable_body(&e))
}

/// The rejection for a body that could not be buffered: one past the route's
/// limit is a `413`, anything else the binder's `400`.
fn unreadable_body(rejection: &BytesRejection) -> ProblemDetails {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ProblemDetails::payload_too_large()
    } else {
        ProblemDetails::validation("", rejection.body_text())
    }
}

/// The body as text, for an action that reads `Request.Body` itself (an image
/// upload's base64). One past the route's limit is the `413` the JSON binder
/// answers, and one that is not UTF-8 is refused as bad base64 is, by a throw.
pub struct TextBody(pub String);

impl<S: Send + Sync> FromRequest<S> for TextBody {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|e| unreadable_body(&e))?;
        String::from_utf8(bytes.into())
            .map(Self)
            .map_err(|_| ServiceError::invalid_input("the body is not UTF-8").into())
    }
}

/// Reads the body of an OPTIONAL parameter, reporting whether its content type
/// is one the JSON binder accepts.
///
/// The gate cannot run first here: ASP.NET only selects an input formatter when
/// there is something to read, so an EMPTY body binds to null whatever the
/// content type says. Measured on `POST /Items/{id}/PlaybackInfo`
/// (`[FromBody] PlaybackInfoDto?`): `text/plain` with an empty body is 200,
/// `text/plain` with `{}` is 415.
async fn read_optional<S: Send + Sync>(
    req: Request,
    state: &S,
) -> Result<(bool, Bytes), ProblemDetails> {
    let json_content_type = is_json_content_type(req.headers());
    let bytes = Bytes::from_request(req, state)
        .await
        .map_err(|e| unreadable_body(&e))?;
    Ok((json_content_type, bytes))
}

/// The JSON **object** body extractor — the replacement for `axum::Json` in
/// extractor position.
///
/// `Json` remains the response type; only the binding side changes, so a
/// handler reads `JsonBody(dto): JsonBody<Dto>` and still returns
/// `Ok(Json(dto))`.
#[derive(Debug, Clone, Copy, Default)]
pub struct JsonBody<T>(pub T);

impl<T, S> FromRequest<S> for JsonBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ProblemDetails;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (method, route) = route_of(&req);
        read_required(req, state)
            .await
            .and_then(|bytes| bind(&bytes, TopLevel::Object))
            .map(Self)
            .map_err(|problem| problem.naming(body_parameter(&method, route.as_ref())))
    }
}

impl<T, S> OptionalFromRequest<S> for JsonBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ProblemDetails;

    /// `[FromBody] T? body` semantics. Measured against 10.11.8 on
    /// `POST /Items/{id}/PlaybackInfo`, all six spellings, both servers
    /// (2026-08-30, item 28c3ad34d0306759137254e7c81d74e0):
    ///
    /// ```text
    ///   absent body                    F=200 J=200
    ///   empty body                     F=200 J=200
    ///   literal null                   F=200 J=200
    ///   array []                       F=400 J=400
    ///   syntax error `{`               F=400 J=400
    ///   {"MaxStreamingBitrate":"nope"} F=400 J=400
    /// ```
    ///
    /// So: an absent body, an empty body and the literal `null` all bind as
    /// `None` and the request is served; a body that is present and malformed —
    /// `[]`, a syntax error, a member the DTO's own types cannot take — is
    /// still a 400. Turning THAT into "no body supplied"
    /// is what axum's `Option<Json<T>>` did with a missing content type only,
    /// while a malformed one became a 422; neither matched.
    ///
    /// A blank body is present too. Measured on Jellyfin 12.4.0, `"   "` is a
    /// 400 keyed `$` with a JSON content type (`PlaybackInfo`,
    /// `POST /Playlists`, `POST /Library/VirtualFolders`), and a 415 with
    /// `text/plain` (`POST /Playlists`).
    ///
    /// "A member the DTO cannot take" is the extractor's half of the rule and
    /// is only as strict as the DTO: this binder refuses what `T`'s
    /// `Deserialize` refuses, so a field whose own deserializer is lenient
    /// still binds. That is not hypothetical — `PlaybackInfoDto`'s numeric
    /// fields used to swallow `{"MaxStreamingBitrate":"nope"}` into `None`
    /// (Ferrofin 200 / Jellyfin 400) until `handlers::item_update::opt_i32` was
    /// made to fail the way `Deserialize<int>` throws.
    ///
    /// A route whose upstream parameter is `[Required]` with
    /// `EmptyBodyBehavior.Allow` still names it when a body fails to bind.
    async fn from_request(req: Request, state: &S) -> Result<Option<Self>, Self::Rejection> {
        let (method, route) = route_of(&req);
        let name =
            |problem: ProblemDetails| problem.naming(body_parameter(&method, route.as_ref()));
        let (json_content_type, bytes) = read_optional(req, state).await.map_err(name)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        if !json_content_type {
            return Err(ProblemDetails::unsupported_media_type());
        }
        match parse_doc(&bytes).map_err(name)? {
            Some(doc) => bind_doc(doc, TopLevel::Object)
                .map(|v| Some(Self(v)))
                .map_err(name),
            None => Ok(None),
        }
    }
}

/// The JSON **array** body extractor.
///
/// Kept separate from [`JsonBody`] rather than inferring the shape from `T`:
/// the expected top-level kind is a property of the operation's DTO, and the
/// check is the whole point — a binder that guesses cannot reject `[]` for an
/// object DTO, which is the leniency this class fix exists to close.
#[derive(Debug, Clone, Copy, Default)]
pub struct JsonSeqBody<T>(pub T);

impl<T, S> FromRequest<S> for JsonSeqBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ProblemDetails;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (method, route) = route_of(&req);
        read_required(req, state)
            .await
            .and_then(|bytes| bind(&bytes, TopLevel::Array))
            .map(Self)
            .map_err(|problem| problem.naming(body_parameter(&method, route.as_ref())))
    }
}

/// The **any-shape** body extractor — the port of `[FromBody] JsonDocument`.
///
/// Exactly one operation binds one upstream (`POST /System/Configuration/{key}`,
/// v10.11.8 Jellyfin.Api/Controllers/ConfigurationController.cs:96), and
/// `JsonDocument` takes any JSON kind — so tightening it to an object would be
/// a divergence Ferrofin invented. An empty or `null` body is still refused: the
/// parameter is `[Required]`. Unlike [`JsonBody`], member names bind
/// case-sensitively, as upstream's own `JsonDefaults.Options` deserialization
/// of the document does.
#[derive(Debug, Clone, Default)]
pub struct JsonValueBody<T>(pub T);

impl<T, S> FromRequest<S> for JsonValueBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ProblemDetails;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (method, route) = route_of(&req);
        read_required(req, state)
            .await
            .and_then(|bytes| bind_document(&bytes))
            .map(Self)
            .map_err(|problem| problem.naming(body_parameter(&method, route.as_ref())))
    }
}

/// Names one `[FromRoute, Required] string` route parameter for
/// [`RequiredRouteString`]. Each such parameter gets a marker type that
/// implements this.
pub trait RouteParameter {
    /// The parameter's name in Jellyfin's route template (`{lyricId}` is
    /// `"lyricId"`), which is the key ASP.NET files its error under.
    const NAME: &'static str;
    /// The name Ferrofin's route template gives the segment. The router names
    /// every parameter at one position after the first name the contract uses
    /// there ([`routes::normalize_contract_path`](crate::routes::normalize_contract_path)),
    /// so `/Artists/{name}` is registered as `/Artists/{itemId}`.
    const ROUTE_NAME: &'static str = Self::NAME;
}

/// The route's values, as [`axum::extract::Path`] reads them, refused as
/// ASP.NET refuses them: a value its converter does not take is the model
/// state's `ValidationProblemDetails`, keyed by the parameter. The key is the
/// name the router has for the segment, and the first bad value answers alone
/// (gl-1672).
#[derive(Debug, Clone, Copy)]
pub struct Path<T>(pub T);

impl<T, S> FromRequestParts<S> for Path<T>
where
    T: serde::de::DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match axum::extract::Path::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(values)) => Ok(Self(values)),
            Err(PathRejection::FailedToDeserializePathParams(error)) => Err(match error.kind() {
                ErrorKind::DeserializeError { key, value, .. }
                | ErrorKind::ParseErrorAtKey { key, value, .. } => {
                    crate::query::invalid_value(key, value).into_response()
                }
                _ => error.into_response(),
            }),
            Err(error) => Err(error.into_response()),
        }
    }
}

/// A `[FromRoute, Required] string` route parameter, bound the way ASP.NET
/// binds one. [`Query`] applies the same rule to query values.
///
/// `SimpleTypeModelBinder` reads a value of nothing but white space
/// (`string.IsNullOrWhiteSpace`) as null (`ConvertEmptyStringToNull`), then
/// `[Required]` fails, and `[ApiController]`'s model-state filter answers
/// `400` "The {name} field is required." before the action runs.
/// [`Path<String>`](Path) takes such a value as it is. Any other value
/// is kept exactly as sent, padding included, because the string binder does
/// not trim.
///
/// Authorization runs before model binding upstream, so a handler lists its
/// auth extractor ahead of this one.
#[derive(Debug, Clone)]
pub struct RequiredRouteString<P>(pub String, pub PhantomData<P>);

impl<P, S> FromRequestParts<S> for RequiredRouteString<P>
where
    P: RouteParameter,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let params = RawPathParams::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let Some((_, value)) = params.iter().find(|(name, _)| *name == P::ROUTE_NAME) else {
            // The handler names a parameter its route does not have. That is
            // a bug in the route table, not a bad request.
            tracing::error!(parameter = P::ROUTE_NAME, "route has no such parameter");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Extension(crate::error::FailureLogged),
            )
                .into_response());
        };
        if let Some(rejection) = blank_route_values([(P::NAME, value)]) {
            return Err(rejection);
        }
        Ok(Self(value.to_owned(), PhantomData))
    }
}

/// [`RequiredRouteString`]'s rule for route values a handler reads itself:
/// a part of one captured segment (`Stream.{routeFormat}`,
/// `{segmentId}.{segmentContainer}`), or a value taken by position because the
/// route repeats a parameter name. The `400` names every blank
/// `(name, value)`, as the model-state filter reports every failing parameter
/// in one body; `None` when each value has text. Values bound by different
/// extractors still answer first-wins (gl-1672).
pub(crate) fn blank_route_values<'a>(
    values: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<Response> {
    validation_failure(
        values
            .into_iter()
            .filter_map(|(name, value)| blank_complaint(name, value)),
    )
}

/// `[Required]`'s `(name, complaint)` about a blank route value, for a
/// handler that files it beside other complaints; `None` when it has text.
pub(crate) fn blank_complaint(name: &str, value: &str) -> Option<(String, String)> {
    value
        .trim()
        .is_empty()
        .then(|| (name.to_owned(), format!("The {name} field is required.")))
}

/// The model-state `400` naming every `(name, complaint)` in one body, as the
/// filter reports every failing parameter; `None` when there are none.
pub(crate) fn validation_failure(
    complaints: impl IntoIterator<Item = (String, String)>,
) -> Option<Response> {
    ProblemDetails::members_validation(complaints).map(IntoResponse::into_response)
}

/// A `[RegularExpression]` pattern the stream routes bind a parameter with.
#[derive(Debug, Clone, Copy)]
pub(crate) enum StreamPattern {
    /// `EncodingHelper.ContainerValidationRegexStr`, on the containers and codecs.
    Container,
    /// `EncodingHelper.LevelValidationRegexStr`, on `level`.
    Level,
}

impl StreamPattern {
    /// The pattern, verbatim as upstream declares it and ASP.NET quotes it.
    const fn regex(self) -> &'static str {
        match self {
            Self::Container => r"^[a-zA-Z0-9\-\._,|]{0,40}$",
            Self::Level => r"-?[0-9]+(?:\.[0-9]+)?",
        }
    }

    /// Whether the pattern matches all of `value`: `RegularExpressionAttribute`
    /// takes only a match that starts at 0 and spans the whole value, so the
    /// unanchored level pattern is anchored too.
    pub(crate) fn matches(self, value: &str) -> bool {
        match self {
            Self::Container => ferrofin_model::media_info::is_valid_stream_identifier(value),
            Self::Level => {
                let digits =
                    |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
                let unsigned = value.trim_prefix('-');
                match unsigned.split_once('.') {
                    Some((whole, fraction)) => digits(whole) && digits(fraction),
                    None => digits(unsigned),
                }
            }
        }
    }
}

/// The `(name, complaint)` the model-state filter files, after authorization
/// and before the action, about a parameter bound with a `[RegularExpression]`
/// ([`StreamPattern`]) whose value fails it, keyed by the parameter's declared
/// name whatever case the query spelled it in ([`validation_failure`] answers
/// with them). An absent or empty value passes, as the attribute passes one,
/// and so does a blank query value, which the binder made `null`.
pub(crate) fn pattern_complaint(
    name: &str,
    value: Option<&str>,
    pattern: StreamPattern,
) -> Option<(String, String)> {
    value
        .filter(|value| !value.is_empty() && !pattern.matches(value))
        .map(|_| {
            (
                name.to_owned(),
                format!(
                    "The field {name} must match the regular expression '{}'.",
                    pattern.regex()
                ),
            )
        })
}

/// The complaint about a `[FromRoute, Required][RegularExpression(
/// ContainerValidationRegexStr)] string container` (`stream.{container}`,
/// `{segmentId}.{container}`): a blank one is [`blank_complaint`]'s alone, as
/// the binder reads it as `null` and the pattern passes a `null`, and one
/// outside the pattern is [`pattern_complaint`]'s; `None` when it binds.
pub(crate) fn route_container_complaint(container: &str) -> Option<(String, String)> {
    blank_complaint("container", container)
        .or_else(|| pattern_complaint("container", Some(container), StreamPattern::Container))
}

/// A route or query `Guid`, bound the way ASP.NET binds one. Extract it as
/// `Path(DotnetGuid(id)): Path<DotnetGuid>`, or by position in a tuple.
///
/// ASP.NET converts a `[FromRoute]` or `[FromQuery]` `Guid` with
/// `GuidConverter`, which is `Guid.Parse`
/// ([`parse_dotnet_guid`](ferrofin_util::guid_extensions::parse_dotnet_guid)):
/// the value is trimmed, and the D, N, B, P and X formats bind. `Uuid`'s own
/// `Deserialize` is `Uuid::parse_str`, which refuses P, X and padding and
/// takes an `urn:uuid:` prefix .NET has no format for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DotnetGuid(pub uuid::Uuid);

impl DotnetGuid {
    /// Parses `value` as `Guid.Parse` does; `None` where that throws.
    pub(crate) fn parse(value: &str) -> Option<uuid::Uuid> {
        ferrofin_util::guid_extensions::parse_dotnet_guid(value)
    }
}

impl<'de> serde::Deserialize<'de> for DotnetGuid {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GuidVisitor;
        impl serde::de::Visitor<'_> for GuidVisitor {
            type Value = DotnetGuid;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a GUID string")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<DotnetGuid, E> {
                DotnetGuid::parse(value)
                    .map(DotnetGuid)
                    .ok_or_else(|| E::custom("not a GUID"))
            }
        }
        deserializer.deserialize_str(GuidVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, serde::Deserialize, Default)]
    #[serde(rename_all = "PascalCase", default)]
    struct Dto {
        limit: Option<i32>,
        names: Vec<String>,
    }

    /// Neither refusal is axum's own text.
    #[rstest::rstest]
    #[case::text(b"text", 200, "text")]
    #[case::not_utf8(b"\xff", 400, "Error processing request.")]
    #[case::past_the_limit(b"12345", 413, r#""title":"Payload Too Large""#)]
    #[tokio::test]
    async fn a_text_body_is_read_or_refused_in_jellyfins_shapes(
        #[case] sent: &'static [u8],
        #[case] status: u16,
        #[case] answer: &str,
    ) {
        use tower::ServiceExt as _;
        async fn echo(TextBody(body): TextBody) -> String {
            body
        }
        let response = axum::Router::new()
            .route("/", axum::routing::post(echo))
            .layer(axum::extract::DefaultBodyLimit::max(4))
            .oneshot(
                Request::post("/")
                    .body(axum::body::Body::from(sent))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status().as_u16(), status);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains(answer), "{body}");
    }

    #[test]
    fn an_object_binds_and_a_sequence_does_not() {
        let dto: Dto = bind(br#"{"Limit":3}"#, TopLevel::Object).expect("object binds");
        assert_eq!(dto.limit, Some(3));
        // The leniency this extractor exists to close: serde's derived impl
        // would take `[]` positionally and hand the handler a defaulted DTO.
        let rejected = bind::<Dto>(b"[]", TopLevel::Object).expect_err("a sequence is not a DTO");
        assert_eq!(rejected.status, 400);
        assert!(bind::<Dto>(br#"["Name"]"#, TopLevel::Object).is_err());
    }

    #[test]
    fn member_names_bind_ignoring_case_through_the_binder() {
        // Sonarr / Radarr send camelCase; Jellyfin's MVC binder ignores case.
        for body in [
            br#"{"limit":3,"names":["a"]}"#.as_slice(),
            br#"{"LIMIT":3,"NAMES":["a"]}"#,
            br#"{"Limit":1,"limit":3,"Names":["a"]}"#,
        ] {
            let dto: Dto = bind(body, TopLevel::Object).expect("binds");
            assert_eq!(dto.limit, Some(3));
            assert_eq!(dto.names, ["a"]);
        }
        // A failing member is still named by path (the DTO's own spelling).
        let rejected = bind::<Dto>(br#"{"names":[{}]}"#, TopLevel::Object).expect_err("rejected");
        assert!(
            rejected
                .errors
                .as_ref()
                .is_some_and(|e| e.keys().any(|k| k.starts_with("$.Names"))),
            "{:?}",
            rejected.errors
        );
    }

    #[test]
    fn an_any_shape_body_takes_every_json_kind_but_still_needs_one() {
        // `[FromBody] JsonDocument` fills from an object, an array or a scalar.
        for body in [br#"{"a":1}"#.as_slice(), b"[1,2]", b"5", br#""x""#] {
            assert!(bind_document::<serde_json::Value>(body).is_ok());
        }
        // …but `[Required]` still refuses an absent one.
        for body in [b"".as_slice(), b"null"] {
            assert!(bind_document::<serde_json::Value>(body).is_err());
        }
    }

    #[test]
    fn a_json_document_body_binds_member_names_exactly() {
        // Upstream deserializes it with `JsonDefaults.Options`: no case fold.
        let dto: Dto = bind_document(br#"{"limit":3,"Names":["a"]}"#).expect("binds");
        assert_eq!(dto.limit, None);
        assert_eq!(dto.names, ["a"]);
        let value: serde_json::Value = bind_document(br#"{"limit":3}"#).expect("value");
        assert_eq!(value, serde_json::json!({"limit":3}));
    }

    #[test]
    fn a_sequence_body_binds_only_a_sequence() {
        let list: Vec<String> = bind(br#"["a","b"]"#, TopLevel::Array).expect("array binds");
        assert_eq!(list, ["a", "b"]);
        assert!(bind::<Vec<String>>(b"{}", TopLevel::Array).is_err());
    }

    #[test]
    fn an_optional_body_is_absent_for_nothing_and_still_strict_for_something() {
        // Measured on Jellyfin 10.11.8, POST /Items/{id}/PlaybackInfo: both of
        // these are served 200 with a null DTO.
        for body in [b"".as_slice(), b"null"] {
            assert!(
                parse_doc(body).expect("not a syntax error").is_none(),
                "an optional body treats {body:?} as absent"
            );
        }
        // …and a body that IS present still binds strictly.
        let doc = parse_doc(b"[]").expect("parses").expect("present");
        assert!(bind_doc::<Dto>(doc, TopLevel::Object).is_err());
    }

    #[test]
    fn an_empty_or_null_body_is_the_non_empty_complaint() {
        for body in [b"".as_slice(), b"null"] {
            let rejected = bind::<Dto>(body, TopLevel::Object).expect_err("rejected");
            assert_eq!(rejected.status, 400);
            assert_eq!(
                rejected.errors.as_ref().and_then(|e| e.get("")),
                Some(&vec![NON_EMPTY_REQUIRED.to_owned()])
            );
        }
    }

    /// A blank body is read, and has no JSON token: System.Text.Json's
    /// syntax error, keyed `$`, on a required and an optional body alike
    /// (measured on Jellyfin 12.4.0).
    #[test]
    fn a_blank_body_is_a_syntax_error_not_an_absent_body() {
        for body in [b"   ".as_slice(), b"\n", b"\t \r\n"] {
            for rejected in [
                parse_doc(body).expect_err("blank is no JSON"),
                bind::<Dto>(body, TopLevel::Object).expect_err("blank is no JSON"),
                bind_document::<serde_json::Value>(body).expect_err("blank is no JSON"),
            ] {
                assert!(
                    rejected.errors.as_ref().is_some_and(|e| e.keys().eq(["$"])),
                    "{body:?}: {:?}",
                    rejected.errors
                );
            }
        }
    }

    #[test]
    fn a_member_that_will_not_convert_is_named_by_path() {
        let rejected = bind::<Dto>(br#"{"Names":[{}]}"#, TopLevel::Object).expect_err("rejected");
        assert_eq!(rejected.status, 400);
        assert!(
            rejected
                .errors
                .as_ref()
                .is_some_and(|e| e.keys().any(|k| k.starts_with("$.Names"))),
            "the failing member is keyed by its path, not by the DTO's type name: {:?}",
            rejected.errors
        );
    }

    #[test]
    fn a_list_body_member_is_keyed_without_a_dot_before_the_index() {
        let rejected =
            bind::<Vec<Dto>>(br#"[{"Names":[{}]}]"#, TopLevel::Array).expect_err("rejected");
        assert!(
            rejected
                .errors
                .as_ref()
                .is_some_and(|e| e.keys().any(|k| k.starts_with("$[0].Names"))),
            "{:?}",
            rejected.errors
        );
    }

    #[test]
    fn a_syntax_error_is_keyed_at_the_document_root() {
        let rejected = bind::<Dto>(b"{", TopLevel::Object).expect_err("rejected");
        assert!(
            rejected
                .errors
                .as_ref()
                .is_some_and(|e| e.contains_key("$"))
        );
    }

    #[test]
    fn the_content_type_gate_matches_the_input_formatter() {
        let mut headers = HeaderMap::new();
        assert!(!is_json_content_type(&headers), "an absent header is 415");
        for ok in [
            "application/json",
            "application/json; charset=utf-8",
            "TEXT/JSON",
            "application/merge-patch+json",
        ] {
            headers.insert(header::CONTENT_TYPE, ok.parse().expect("header"));
            assert!(is_json_content_type(&headers), "{ok} is JSON");
        }
        for bad in ["text/plain", "application/xml", "application/jsonish"] {
            headers.insert(header::CONTENT_TYPE, bad.parse().expect("header"));
            assert!(!is_json_content_type(&headers), "{bad} is not JSON");
        }
    }

    #[test]
    fn the_problem_document_carries_the_shape_aspnet_sends() {
        let json = |problem: ProblemDetails| -> serde_json::Value {
            serde_json::from_str(&problem.to_json()).expect("json")
        };
        let body = json(ProblemDetails::validation("$", "nope"));
        assert_eq!(body["type"], VALIDATION_TYPE);
        assert_eq!(body["title"], VALIDATION_TITLE);
        assert_eq!(body["status"], 400);
        assert_eq!(body["errors"]["$"][0], "nope");
        // A 415 carries no `errors` member at all.
        let media = json(ProblemDetails::unsupported_media_type());
        assert_eq!(media["status"], 415);
        assert!(media.get("errors").is_none());
    }

    /// `ModelStateDictionary`'s order: a tree of segments, children by
    /// length then name ignoring case, a parent before its children.
    #[test]
    fn errors_are_written_in_model_state_order() {
        let mut keys = vec![
            "startIndex",
            "searchTerm",
            "request",
            "$[0].Name",
            "userId",
            "$.LongMemberName",
            "",
            "limit",
            "$",
            "Limit",
        ];
        keys.sort_by(|a, b| model_state_order(a, b));
        assert_eq!(
            keys,
            [
                "",
                "$",
                "$[0].Name",
                "$.LongMemberName",
                "limit",
                "Limit",
                "userId",
                "request",
                "searchTerm",
                "startIndex",
            ]
        );
    }

    /// `{name}` for the [`RequiredRouteString`] tests.
    struct Name;

    impl RouteParameter for Name {
        const NAME: &'static str = "name";
    }

    /// `(status, body)` for `GET uri` on a router whose two routes bind
    /// [`RequiredRouteString<Name>`]: `/named/{name}` has the parameter, and
    /// `/other/{other}` does not.
    async fn bind_route_string(uri: &str) -> (StatusCode, String) {
        let response = route_string_response(uri).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The whole response [`bind_route_string`] reads.
    async fn route_string_response(uri: &str) -> axum::response::Response {
        use tower::ServiceExt as _;
        async fn echo(RequiredRouteString(value, _): RequiredRouteString<Name>) -> String {
            format!("[{value}]")
        }
        let app = axum::Router::new()
            .route("/named/{name}", axum::routing::get(echo))
            .route("/other/{other}", axum::routing::get(echo));
        app.oneshot(
            Request::get(uri)
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await
        .expect("response")
    }

    #[rstest::rstest]
    #[case::plain("/named/abc", "[abc]")]
    #[case::padded_is_kept("/named/%20abc%20", "[ abc ]")]
    #[case::decoded("/named/a%2Fb", "[a/b]")]
    #[tokio::test]
    async fn a_required_route_string_keeps_any_value_with_text(
        #[case] uri: &str,
        #[case] bound: &str,
    ) {
        assert_eq!(
            bind_route_string(uri).await,
            (StatusCode::OK, bound.to_owned())
        );
    }

    #[rstest::rstest]
    #[case::space("/named/%20")]
    #[case::tab_and_line_feed("/named/%09%0A")]
    #[case::no_break_space("/named/%C2%A0")]
    #[case::ideographic_space("/named/%E3%80%80")]
    #[tokio::test]
    async fn a_blank_required_route_string_is_the_validation_400(#[case] uri: &str) {
        let (status, body) = bind_route_string(uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            crate::test_support::without_trace_id(serde_json::from_str(&body).expect("json")),
            serde_json::json!({
                "type": VALIDATION_TYPE,
                "title": VALIDATION_TITLE,
                "status": 400,
                "errors": { "name": ["The name field is required."] },
            })
        );
    }

    /// Each value as stock Jellyfin 12.4 judged it on `master.m3u8` (`true`:
    /// the action ran; `false`: the pattern's `400`).
    #[rstest::rstest]
    #[case::level_decimal(StreamPattern::Level, "4.1", true)]
    #[case::level_negative(StreamPattern::Level, "-41", true)]
    #[case::level_word(StreamPattern::Level, "abc", false)]
    #[case::level_exponent(StreamPattern::Level, "1e1", false)]
    #[case::level_leading_space(StreamPattern::Level, " 41", false)]
    #[case::level_trailing_dot(StreamPattern::Level, "41.", false)]
    #[case::level_two_dots(StreamPattern::Level, "4.1.2", false)]
    #[case::level_line_break(StreamPattern::Level, "41\n", false)]
    #[case::container_forty(StreamPattern::Container, &"a".repeat(40), true)]
    #[case::container_forty_one(StreamPattern::Container, &"a".repeat(41), false)]
    #[case::container_line_break(StreamPattern::Container, "ts\n", false)]
    #[case::container_leading_space(StreamPattern::Container, " mp4", false)]
    fn a_pattern_matches_the_whole_value(
        #[case] pattern: StreamPattern,
        #[case] value: &str,
        #[case] matches: bool,
    ) {
        assert_eq!(pattern.matches(value), matches, "{value:?}");
        assert_eq!(
            pattern_complaint("v", Some(value), pattern).is_none(),
            matches,
            "{value:?}"
        );
    }

    #[test]
    fn an_absent_or_empty_value_passes_every_pattern() {
        for pattern in [StreamPattern::Container, StreamPattern::Level] {
            assert!(pattern_complaint("v", None, pattern).is_none());
            assert!(pattern_complaint("v", Some(""), pattern).is_none());
        }
    }

    #[tokio::test]
    async fn a_required_route_string_its_route_lacks_is_a_500() {
        let response = route_string_response("/other/abc").await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        // Logged where it is found, so the request span does not log it again.
        assert!(
            response
                .extensions()
                .get::<crate::error::FailureLogged>()
                .is_some()
        );
    }
}
