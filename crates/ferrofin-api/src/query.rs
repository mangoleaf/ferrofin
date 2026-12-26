//! Case-insensitive query binding shared by every typed API handler.
//!
//! Discover serde's accepted field names (including aliases) without constructing
//! a value. Fold only those names; raw queries retain their spelling. Scalars
//! bind the first occurrence, as ASP.NET's `SimpleTypeModelBinder.FirstValue`
//! does, unless the DTO declares them single-valued. Only declared collections
//! merge. Values remain percent-encoded until deserialization, so a comma in a
//! scalar is never split.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;

use axum::extract::{FromRequestParts, MatchedPath};
use axum::http::{Method, StatusCode, Uri, request::Parts};
use axum::response::{IntoResponse, Response};
use serde::de::{self, DeserializeOwned, Visitor};

use crate::extract::ProblemDetails;

pub(crate) mod value;

/// Case-insensitive query binding with first-value scalars and merged collections.
#[derive(Debug, Clone, Copy, Default)]
pub struct Query<T>(pub T);

/// A query binding failure: every failing member with ASP.NET's complaint
/// about it, answered as the `[ApiController]` model-state filter answers,
/// a `400` `ValidationProblemDetails` ([`ProblemDetails`]) keyed by member.
#[derive(Debug)]
pub struct QueryRejection(Vec<(String, String)>);

impl fmt::Display for QueryRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid query")?;
        for (member, complaint) in &self.0 {
            write!(f, "; {member}: {complaint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for QueryRejection {}

impl IntoResponse for QueryRejection {
    fn into_response(self) -> Response {
        match ProblemDetails::members_validation(self.0) {
            Some(problem) => problem.into_response(),
            // Never built empty: a rejection names a member.
            None => StatusCode::BAD_REQUEST.into_response(),
        }
    }
}

/// Collection fields carried as delimited strings by a typed query DTO.
///
/// Every other field is scalar. Metadata belongs to the DTO because names such
/// as `id`, `sortBy` and `type` have different cardinality on different routes.
pub trait QueryParameters: DeserializeOwned {
    /// Accepted field names and their collection delimiters (comma or pipe).
    const COLLECTIONS: &'static [(&'static str, char)];

    /// Scalar fields bound only when their key is given exactly once, a
    /// repeated one binding as absent (`LegacyDateTimeModelBinder`'s
    /// `Values.Count == 1`).
    const SINGLE_VALUED: &'static [&'static str] = &[];
}

impl QueryParameters for Vec<(String, String)> {
    const COLLECTIONS: &'static [(&'static str, char)] = &[];
}

/// Keep each module's cardinality declarations beside its query DTOs. Requiring
/// the trait on the extractor makes a newly added DTO an explicit audit point.
macro_rules! query_parameters {
    ($($ty:ident { $($field:literal => $delimiter:literal),* $(,)? }
        $(once [$($once:literal),* $(,)?])?
        => [$($route:expr),* $(,)?];)*) => {
        $(impl $crate::query::QueryParameters for $ty {
            const COLLECTIONS: &'static [(&'static str, char)] = &[$(($field, $delimiter)),*];
            $(const SINGLE_VALUED: &'static [&'static str] = &[$($once),*];)?
        })*

        #[cfg(test)]
        mod query_contract {
            #[test]
            fn collection_metadata_matches_contract() {
                $($crate::query::tests::assert_contract::<super::$ty>(&[$($route),*]);)*
            }
        }
    };
}

pub(crate) use query_parameters;

impl<T: QueryParameters> Query<T> {
    /// Binds query parameters using the same rules as the HTTP extractor.
    ///
    /// # Errors
    /// Returns an HTTP 400 query rejection when a value cannot bind to `T`.
    pub fn try_from_uri(uri: &Uri) -> Result<Self, QueryRejection> {
        Self::bind(uri, &[], &[])
    }

    /// Binds `uri`'s query, treating an empty value of a `non_nullable` member
    /// as invalid and an absent or blank `required` one as missing.
    fn bind(
        uri: &Uri,
        non_nullable: &[String],
        required: &[String],
    ) -> Result<Self, QueryRejection> {
        let fields = fields::<T>();
        let query = uri.query().unwrap_or_default();
        // Bind directly: adding '=' to bare parameters can grow an otherwise
        // valid request beyond http::Uri's size limit.
        let normalized = normalize(query, fields, T::COLLECTIONS, T::SINGLE_VALUED);
        let normalized = normalized.as_deref().unwrap_or(query);
        // Raw pairs (no members) keep `serde_urlencoded`.
        if fields.is_empty() {
            return serde_urlencoded::from_str(normalized).map(Self).map_err(
                |e: serde_urlencoded::de::Error| {
                    QueryRejection(vec![root_complaint(e.to_string())])
                },
            );
        }
        let pairs = form_urlencoded::parse(normalized.as_bytes());
        // A struct DTO's values convert like ASP.NET's `SimpleTypeModelBinder`
        // (`value.rs`), and like its model state the rejection names every
        // failing member: those `CheckModel` and `[Required]` refuse, then
        // each value that does not convert, binding again without the members
        // already named (at most once per member the DTO declares).
        let mut failures = value::complaints(query, non_nullable, required);
        loop {
            let input = pairs.filter(|(key, _)| {
                !failures
                    .iter()
                    .any(|(member, _)| member.eq_ignore_ascii_case(key))
            });
            let error = match serde_path_to_error::deserialize(value::Pairs { input }) {
                Ok(bound) if failures.is_empty() => return Ok(Self(bound)),
                Ok(_) => break,
                Err(error) => error,
            };
            let member = error.path().to_string();
            if member == "." || failures.iter().any(|(m, _)| *m == member) {
                // A struct-level failure (a member the DTO cannot do without)
                // comes after every value has bound; one for a member already
                // named adds nothing.
                if failures.is_empty() {
                    failures.push(root_complaint(error.into_inner().to_string()));
                }
                break;
            }
            let complaint = value::invalid(query, &member, error.inner());
            failures.push((member, complaint));
        }
        Err(QueryRejection(failures))
    }
}

/// The complaint for a failure serde reports at the query's root: serde's
/// "missing field" for a member the DTO cannot do without is `[Required]`'s
/// "The X field is required."; anything else keeps its text under `""`.
fn root_complaint(message: String) -> (String, String) {
    match message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.strip_suffix('`'))
    {
        Some(member) => (
            member.to_owned(),
            format!("The {member} field is required."),
        ),
        None => (String::new(), message),
    }
}

impl<T: QueryParameters + Send, S: Send + Sync> FromRequestParts<S> for Query<T> {
    type Rejection = QueryRejection;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let (non_nullable, required) = parts
            .extensions
            .get::<MatchedPath>()
            .map_or((&[][..], &[][..]), |route| {
                members(&parts.method, route.as_str())
            });
        std::future::ready(Self::bind(&parts.uri, non_nullable, required))
    }
}

impl<T> Deref for Query<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for Query<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

/// A generated per-action table of query member names, or of the body
/// parameter ([`BODY`]). `contracts/gen_query_nullability.py` writes them from
/// every upstream action's own route attributes and parameters.
struct RouteTable {
    /// The generated JSON, keyed `METHOD /Upstream/{route}`.
    json: &'static str,
    /// Parsed on first use, keyed by [`route_shape`].
    parsed: OnceLock<HashMap<String, Vec<String>>>,
}

/// Members whose C# type is a non-nullable value type, which `CheckModel`
/// refuses empty: "The value '' is invalid.".
static NON_NULLABLE: RouteTable = RouteTable {
    json: include_str!("query/non_nullable.json"),
    parsed: OnceLock::new(),
};

/// Members `[Required]` refuses null for (`[Required]`, or a non-nullable
/// `string` without a default): absent, or blank and not a value type, "The X
/// field is required.".
static REQUIRED: RouteTable = RouteTable {
    json: include_str!("query/required.json"),
    parsed: OnceLock::new(),
};

/// Each action's `[FromBody]` parameter, Jellyfin's and the ported plugins':
/// `[name, message]`, the entry ASP.NET files beside the complaint when a
/// required body fails to bind, or empty when it files none (a nullable `X?`
/// parameter, a plugin built without nullable reference types, a controller
/// without `[ApiController]`).
static BODY: RouteTable = RouteTable {
    json: include_str!("query/body.json"),
    parsed: OnceLock::new(),
};

/// The `table` members of the action at `method` + `route` (an axum route
/// template). Routes are compared by [`route_shape`]; a route upstream does
/// not serve has none.
fn lookup(table: &'static RouteTable, method: &Method, route: &str) -> &'static [String] {
    let table = table.parsed.get_or_init(|| {
        let generated: HashMap<String, Vec<String>> =
            serde_json::from_str(table.json).expect("generated query table is valid");
        generated
            .into_iter()
            .filter_map(|(operation, names)| {
                let (method, path) = operation.split_once(' ')?;
                Some((format!("{method} {}", route_shape(path)), names))
            })
            .collect()
    });
    table
        .get(&format!("{} {}", method.as_str(), route_shape(route)))
        .map_or(&[], Vec::as_slice)
}

/// A route's (non-nullable, required) members.
type Members = (&'static [String], &'static [String]);

/// Route members by method and the router's own template.
type ByTemplate = HashMap<Method, HashMap<Box<str>, Members>>;

/// [`lookup`]'s answers by method and the router's own template, so a request
/// resolves its route without allocating; bounded by the routes registered.
static BY_TEMPLATE: std::sync::LazyLock<std::sync::RwLock<ByTemplate>> =
    std::sync::LazyLock::new(Default::default);

/// Both tables' members for the action at `method` + `route` (the matched
/// axum template), computed once per template.
fn members(method: &Method, route: &str) -> Members {
    let cached = BY_TEMPLATE
        .read()
        .ok()
        .and_then(|by_method| by_method.get(method)?.get(route).copied());
    if let Some(found) = cached {
        return found;
    }
    let found = (
        lookup(&NON_NULLABLE, method, route),
        lookup(&REQUIRED, method, route),
    );
    if let Ok(mut by_method) = BY_TEMPLATE.write() {
        by_method
            .entry(method.clone())
            .or_default()
            .insert(route.into(), found);
    }
    found
}

/// The query members upstream requires present on `method` + `route` (the
/// table the extractor enforces), for tests that build valid requests.
#[cfg(any(test, feature = "test-util"))]
pub(crate) fn required_members(method: &Method, route: &str) -> &'static [String] {
    lookup(&REQUIRED, method, route)
}

/// The `(key, message)` ASP.NET adds for the action's `[FromBody]` parameter
/// at `method` + `route` (the matched axum template) when its body fails to
/// bind: the C# parameter's name and "The {name} field is required.". `None`
/// when ASP.NET files no entry, and for a route neither Jellyfin nor a ported
/// plugin serves.
pub(crate) fn body_parameter(method: &Method, route: &str) -> Option<(&'static str, &'static str)> {
    match lookup(&BODY, method, route) {
        [name, message] => Some((name, message)),
        _ => None,
    }
}

/// A route template with every parameter segment erased and literals
/// case-folded (`/Users/{userId}/Items` and `/Users/{user_id}/items` are one
/// shape), so upstream's templates match the router's.
fn route_shape(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment.contains('{') {
                "{}".to_owned()
            } else {
                segment.to_ascii_lowercase()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The query keys a DTO binds: serde calls `deserialize_struct` with aliases as
/// well as declared names.
pub(crate) fn fields<T: DeserializeOwned>() -> &'static [&'static str] {
    match T::deserialize(Capture) {
        Err(Captured(fields)) => fields,
        Ok(_) => &[],
    }
}

/// A deliberate deserialization stop carrying the struct's field names.
#[derive(Debug)]
struct Captured(&'static [&'static str]);

impl fmt::Display for Captured {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("query field capture")
    }
}

impl std::error::Error for Captured {}

impl de::Error for Captured {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self(&[])
    }
}

/// Reads schema names without asking serde to visit any values.
struct Capture;

impl<'de> de::Deserializer<'de> for Capture {
    type Error = Captured;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(Captured(&[]))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        Err(Captured(fields))
    }

    // Wrappers bind the inner struct's members as well.
    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map enum
        identifier ignored_any
    }
}

/// Rewrites recognized keys, keeping the first scalar and every collection value,
/// and dropping a `single_valued` key given more than once. Non-struct queries
/// (e.g. raw pairs) remain untouched. Delimiters describe the handler's existing
/// string representation; commas inside scalar values are data.
fn normalize(
    query: &str,
    fields: &[&str],
    collections: &[(&str, char)],
    single_valued: &[&str],
) -> Option<String> {
    if fields.is_empty() || query.is_empty() {
        return None;
    }
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut changed = false;
    for pair in query.split('&') {
        let (raw_key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decoded_key(raw_key);
        // Always pick the same spelling, even if two serde aliases differ only
        // in case. Otherwise `MaxWidth` and `maxWidth` would remain separate.
        let canonical = fields
            .iter()
            .copied()
            .find(|f| f.eq_ignore_ascii_case(&key));
        let Some(key) = canonical else {
            groups.push((pair, Vec::new()));
            continue;
        };
        changed |= key != raw_key;
        if let Some((_, values)) = groups.iter_mut().find(|(k, v)| *k == key && !v.is_empty()) {
            if collections
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(key))
                || single_valued.contains(&key)
            {
                values.push(value);
            }
            changed = true;
        } else {
            groups.push((key, vec![value]));
        }
    }
    changed.then(|| {
        groups
            .into_iter()
            .filter(|(key, values)| values.len() < 2 || !single_valued.contains(key))
            .map(|(key, values)| {
                if values.is_empty() {
                    key.to_owned()
                } else {
                    let delimiter = collections.iter().find_map(|(name, delimiter)| {
                        name.eq_ignore_ascii_case(key).then_some(*delimiter)
                    });
                    // Keep inserted separators encoded alongside original values.
                    let separator = if delimiter == Some('|') { "%7C" } else { "," };
                    let key: String = form_urlencoded::byte_serialize(key.as_bytes()).collect();
                    format!("{key}={}", values.join(separator))
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    })
}

/// The C# value of an enum's `default(T)`, which [`collection_values`]' `None`
/// binds in an enum array.
pub(crate) const ENUM_DEFAULT: &str = "0";

/// The elements a `[FromQuery] T[]` with no delimited binder takes from the
/// query's decoded pairs, as ASP.NET's `CollectionModelBinder` collects them
/// (measured on Jellyfin 12.4). Keys match ignoring case, and no value is split:
/// - every value of the plain key (`?id=a&ID=b`), which hides the forms below;
/// - else, when the query names its indexes (`?id.index=x&id[x]=a`), the value
///   at each, `None` (`default(T)`) where none is given;
/// - else `id[0]`, `id[1]`, … up to the first index not given.
///
/// A query with no key under `name` is read under the empty name (`?[0]=a`).
///
/// An index named twice counts once, where upstream repeats its value: a short
/// query could otherwise multiply a long value thousands of times.
pub(crate) fn collection_values<'a>(
    pairs: &'a [(String, String)],
    name: &str,
) -> Vec<Option<&'a str>> {
    let plain: Vec<_> = pairs
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| Some(value.as_str()))
        .collect();
    if !plain.is_empty() {
        return plain;
    }
    // What follows the name in a key under it: `[0]`, `.index`.
    let under_name = |key: &'a str| {
        let (head, rest) = key.split_at_checked(name.len())?;
        (head.eq_ignore_ascii_case(name) && rest.starts_with(['[', '.'])).then_some(rest)
    };
    let named = pairs.iter().any(|(key, _)| under_name(key).is_some());
    let mut elements = HashMap::new();
    let mut indexes = Vec::new();
    for (key, value) in pairs {
        let (key, index) = if named {
            (under_name(key), ".index")
        } else {
            (Some(key.as_str()), "index")
        };
        match key {
            Some(key) if key.starts_with('[') => {
                elements
                    .entry(key.to_ascii_lowercase())
                    .or_insert(value.as_str());
            }
            Some(key) if key.eq_ignore_ascii_case(index) => {
                indexes.push(format!("[{}]", value.to_ascii_lowercase()));
            }
            _ => {}
        }
    }
    if indexes.is_empty() {
        return (0..elements.len())
            .map_while(|index| elements.get(&format!("[{index}]")).copied().map(Some))
            .collect();
    }
    let mut seen = HashSet::new();
    indexes
        .iter()
        .filter(|index| seen.insert(*index))
        .map(|index| elements.get(index).copied())
        .collect()
}

/// Decode form-encoded names before matching, without decoding their values.
fn decoded_key(key: &str) -> Cow<'_, str> {
    if !key.contains(['%', '+']) {
        return Cow::Borrowed(key);
    }
    form_urlencoded::parse(key.as_bytes())
        .next()
        .map_or(Cow::Borrowed(""), |(key, _)| key)
}

/// ASP.NET's complaint about a value that does not convert to the type of the
/// parameter `name`: the model-state `400` keyed by it.
pub(crate) fn invalid_value(name: &str, raw: &str) -> ProblemDetails {
    ProblemDetails::member_validation(name, format!("The value '{raw}' is not valid."))
}

/// `EnumTypeModelBinder`'s complaint about a value that names no member of the
/// enum parameter `name`, blank included.
pub(crate) fn undefined_value(name: &str, raw: &str) -> ProblemDetails {
    ProblemDetails::member_validation(name, format!("The value '{raw}' is invalid."))
}

/// ASP.NET's complaint about a `[Required]` parameter the request leaves out.
pub(crate) fn missing_value(name: &str) -> ProblemDetails {
    ProblemDetails::member_validation(name, format!("The {name} field is required."))
}

/// Binds one required numeric route segment as ASP.NET binds a route value,
/// with the rules the query binder ports (an integer trimmed, also in the `0x`,
/// `#` and `&h` hex forms; a double through `DoubleModelBinder`, with group
/// separators and no `inf`; measured on 12.4), a failure being the `400` its
/// model binder produces for `[FromRoute, Required] int`/`double`. A NUL,
/// which the query binder takes after a number, is a `400` here: Kestrel
/// refuses a path holding one before any route runs (measured on 12.4).
pub(crate) fn bind_route_number<T: serde::de::DeserializeOwned>(
    raw: &str,
    name: &str,
) -> Result<T, ProblemDetails> {
    if raw.contains('\0') {
        return Err(invalid_value(name, raw));
    }
    T::deserialize(crate::query::value::Value::nullable(raw)).map_err(|_| invalid_value(name, raw))
}

/// Binds a required enum route segment (`[FromRoute, Required]
/// GeneralCommandType command`) as ASP.NET binds a route value: `bind` converts
/// it as a query enum is converted ([`value`]; a wire enum through
/// [`defined_enum`](crate::handlers::query_parse::defined_enum)), and a blank
/// value or a number no member has is `EnumTypeModelBinder`'s "The value '99'
/// is invalid.", one that does not convert "The value 'x' is not valid.", in
/// the model-state `400` keyed by `name` (measured on Jellyfin 12.4).
pub(crate) fn bind_route_enum<T>(
    raw: &str,
    name: &str,
    bind: impl FnOnce(value::Value<'static>) -> Result<T, serde_urlencoded::de::Error>,
) -> Result<T, ProblemDetails> {
    if raw.trim().is_empty() {
        return Err(undefined_value(name, raw));
    }
    bind(value::Value::nullable(raw.to_owned())).map_err(|error| {
        if error.to_string() == value::UNDEFINED_ENUM {
            undefined_value(name, raw)
        } else {
            invalid_value(name, raw)
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{Query, QueryParameters, bind_route_enum, bind_route_number};

    /// `[FromRoute, Required] GeneralCommandType command` (measured on
    /// Jellyfin 12.4 with `POST /Sessions/{id}/Command/{command}`).
    #[tokio::test]
    async fn route_enums_refuse_undefined_numbers() {
        use ferrofin_model::session::GeneralCommandType;
        let bind = |raw: &str| {
            bind_route_enum::<GeneralCommandType>(
                raw,
                "command",
                crate::handlers::query_parse::defined_enum,
            )
        };
        assert_eq!(bind("mute").ok(), Some(GeneralCommandType::Mute));
        assert_eq!(bind(" 0 ").ok(), Some(GeneralCommandType::MoveUp));
        for (raw, complaint) in [
            ("99", "The value '99' is invalid."),
            ("-1", "The value '-1' is invalid."),
            (" ", "The value ' ' is invalid."),
            ("Nope", "The value 'Nope' is not valid."),
        ] {
            let response = axum::response::IntoResponse::into_response(bind(raw).expect_err(raw));
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            // Byte for byte but for the `traceId`'s value, which both carry.
            let expected = super::ProblemDetails::member_validation("command", complaint).to_json();
            let document = |json: &str| {
                json.rsplit_once(r#","traceId":"#)
                    .map(|(document, _)| document.to_owned())
            };
            let body = std::str::from_utf8(&body).expect("utf-8");
            assert!(document(body).is_some(), "{raw}: {body}");
            assert_eq!(document(body), document(&expected), "{raw}");
        }
    }

    #[test]
    fn route_numbers_reject_garbage() {
        assert_eq!(bind_route_number::<i32>("400", "maxWidth").ok(), Some(400));
        assert_eq!(
            bind_route_number::<f64>("50", "percentPlayed").ok(),
            Some(50.0)
        );
        assert!(bind_route_number::<i32>("abc", "unplayedCount").is_err());
        assert!(bind_route_number::<f64>("xyz", "percentPlayed").is_err());
        // The binder's forms, measured on 12.4.
        assert_eq!(bind_route_number::<i32>("0x10", "maxWidth").ok(), Some(16));
        assert_eq!(bind_route_number::<i32>(" #10 ", "maxWidth").ok(), Some(16));
        assert_eq!(bind_route_number::<i32>("&h10", "maxWidth").ok(), Some(16));
        assert!(bind_route_number::<i32>("2147483648", "maxWidth").is_err());
        assert!(bind_route_number::<f64>("inf", "percentPlayed").is_err());
        // Kestrel refuses a NUL in the path; the query binder takes one.
        assert!(bind_route_number::<i32>("1\0", "maxWidth").is_err());
        assert!(bind_route_number::<f64>("1\0", "percentPlayed").is_err());
        assert_eq!(
            bind_route_number::<f64>("1,000", "percentPlayed").ok(),
            Some(1000.0)
        );
    }

    /// Audit every implemented query field against the newest vendored operation
    /// that declares it. The older contract still covers removed/legacy routes;
    /// newer cardinality takes precedence (e.g. DELETE /Devices now takes ids).
    pub(crate) fn assert_contract<T: super::QueryParameters>(routes: &[(&str, &str)]) {
        use std::sync::OnceLock;
        static SPECS: OnceLock<[serde_json::Value; 2]> = OnceLock::new();
        let specs = SPECS.get_or_init(|| {
            [
                serde_json::from_str(include_str!(
                    "../../../contracts/jellyfin-openapi-12.1.0.json"
                ))
                .unwrap(),
                serde_json::from_str(include_str!(
                    "../../../contracts/jellyfin-openapi-10.11.8.json"
                ))
                .unwrap(),
            ]
        });
        let fields = super::fields::<T>();
        for &(name, delimiter) in T::COLLECTIONS {
            assert!(
                fields.iter().any(|f| f.eq_ignore_ascii_case(name)),
                "{}: unknown collection {name}",
                std::any::type_name::<T>()
            );
            assert!(matches!(delimiter, ',' | '|'));
        }
        for name in T::SINGLE_VALUED {
            assert!(
                fields.contains(name),
                "{}: unknown single-valued {name}",
                std::any::type_name::<T>()
            );
        }
        for &(method, path) in routes {
            assert!(
                specs
                    .iter()
                    .any(|spec| spec["paths"][path][method].is_object()),
                "unknown operation: {method} {path}"
            );
            for field in fields {
                let param = specs.iter().find_map(|spec| {
                    spec["paths"][path][method]["parameters"]
                        .as_array()?
                        .iter()
                        .find(|p| {
                            p["in"] == "query"
                                && p["name"]
                                    .as_str()
                                    .is_some_and(|name| name.eq_ignore_ascii_case(field))
                        })
                });
                if let Some(param) = param {
                    let collection = T::COLLECTIONS
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case(field));
                    assert_eq!(
                        collection,
                        param["schema"]["type"] == "array",
                        "{}: {method} {path}?{field}",
                        std::any::type_name::<T>()
                    );
                }
            }
        }
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Parameters {
        #[serde(alias = "DeviceId")]
        device_id: Option<String>,
        #[serde(rename = "is4K")]
        is_4k: Option<bool>,
    }

    impl super::QueryParameters for Parameters {
        const COLLECTIONS: &'static [(&'static str, char)] = &[];
    }

    #[test]
    fn a_route_resolves_once_then_from_its_template() {
        use axum::http::Method;
        let route = "/Users/{userId}/Items/Latest";
        let first = super::members(&Method::GET, route);
        assert_eq!(
            first,
            (
                super::lookup(&super::NON_NULLABLE, &Method::GET, route),
                super::lookup(&super::REQUIRED, &Method::GET, route),
            )
        );
        assert!(!first.0.is_empty(), "{:?}", first.0);
        let cached = super::BY_TEMPLATE.read().expect("cache")[&Method::GET][route];
        assert!(std::ptr::eq(cached.0, first.0) && std::ptr::eq(cached.1, first.1));
        assert_eq!(super::members(&Method::GET, route), first);
    }

    #[test]
    fn the_generated_non_nullable_table_resolves_router_templates() {
        use axum::http::Method;
        // `GetItems`: `bool enableTotalRecordCount = true` (non-nullable);
        // `GetLatestMedia`: `int limit = 20`, `bool groupItems = true`.
        assert!(
            super::lookup(&super::NON_NULLABLE, &Method::GET, "/Items")
                .contains(&"enableTotalRecordCount".to_owned())
        );
        let latest = super::lookup(&super::NON_NULLABLE, &Method::GET, "/Items/Latest");
        assert!(latest.contains(&"limit".to_owned()) && latest.contains(&"groupItems".to_owned()));
        // Obsolete actions the OpenAPI document omits, under the router's own
        // parameter names and literal case, and HEAD aliases.
        assert!(
            super::lookup(&super::NON_NULLABLE, &Method::GET, "/users/{user_id}/items")
                .contains(&"enableTotalRecordCount".to_owned())
        );
        assert!(
            super::lookup(
                &super::NON_NULLABLE,
                &Method::HEAD,
                "/Audio/{item_id}/universal"
            )
            .contains(&"enableRedirection".to_owned())
        );
        // A ported plugin's members, from its controller and its own enums
        // (gl-2161): upstream's `{segmentId}` is the router's `{itemId}`. A
        // `string` is required but never "invalid" (gl-2176).
        let editor = "/MediaSegmentsApi/{itemId}";
        assert_eq!(
            super::lookup(&super::NON_NULLABLE, &Method::DELETE, editor),
            ["itemId"]
        );
        assert_eq!(
            super::required_members(&Method::DELETE, editor),
            ["itemId", "type"]
        );
        assert_eq!(
            super::lookup(&super::NON_NULLABLE, &Method::POST, editor),
            &[] as &[String]
        );
        assert_eq!(
            super::required_members(&Method::POST, editor),
            ["providerId"]
        );
        assert_eq!(
            super::lookup(
                &super::NON_NULLABLE,
                &Method::POST,
                "/Intros/EraseTimestamps"
            ),
            ["eraseCache", "eraseTombstones", "mode"]
        );
        assert_eq!(
            super::required_members(&Method::POST, "/Intros/EraseTimestamps"),
            &[] as &[String]
        );
        // A nullable member is never listed; an unknown route has none.
        assert!(
            !super::lookup(&super::NON_NULLABLE, &Method::GET, "/Items")
                .contains(&"isFavorite".to_owned())
        );
        let found = super::lookup(&super::NON_NULLABLE, &Method::GET, "/NotAContractRoute");
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn the_generated_body_table_names_each_actions_parameter() {
        use axum::http::Method;
        assert_eq!(
            super::body_parameter(&Method::POST, "/Users/ForgotPassword"),
            Some((
                "forgotPasswordRequest",
                "The forgotPasswordRequest field is required."
            ))
        );
        // The router's own parameter names and literal case.
        assert_eq!(
            super::body_parameter(&Method::POST, "/users/{user_id}/items/{item_id}/userdata")
                .map(|(name, _)| name),
            Some("userDataDto")
        );
        assert_eq!(
            super::body_parameter(&Method::POST, "/Backup/Restore").map(|(_, message)| message),
            Some("A value for the 'archiveRestoreDto' parameter or property was not provided.")
        );
        // A ported plugin's own parameter, from its controller (gl-1673).
        for (route, name) in [
            ("/Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo", "body"),
            ("/Episode/{Id}/Timestamps", "timestamps"),
            ("/Intros/AnalyzerActions/UpdateSeason", "request"),
            ("/Intros/DisabledEpisodes/Update", "request"),
            ("/MediaSegmentsApi/{itemId}", "segment"),
        ] {
            assert_eq!(
                super::body_parameter(&Method::POST, route),
                Some((name, format!("The {name} field is required.").as_str())),
                "{route}"
            );
        }
        // A nullable parameter, one in a plugin built without nullable
        // reference types (LDAP-Auth), one on a controller without
        // `[ApiController]` (File Transformation), a route with no body and an
        // unknown route.
        for route in [
            "/Items/{itemId}/PlaybackInfo",
            "/Ldap/TestServerBind",
            "/FileTransformation/RegisterTransformation",
            "/Items/{itemId}/Refresh",
            "/Nope",
        ] {
            assert_eq!(super::body_parameter(&Method::POST, route), None, "{route}");
        }
    }

    /// Every JSON body in the vendored contracts, and every route in
    /// `handlers::PLUGIN_ROUTES`, has a row, so each body route either names
    /// its parameter or is known to file none.
    #[test]
    fn every_json_body_has_a_body_table_row() {
        let rows: std::collections::HashSet<String> = serde_json::from_str::<
            std::collections::HashMap<String, Vec<String>>,
        >(super::BODY.json)
        .expect("generated body table is valid")
        .into_keys()
        .map(|operation| shape_of(&operation))
        .collect();
        let mut missing = Vec::new();
        for spec in [
            include_str!("../../../contracts/jellyfin-openapi-10.11.8.json"),
            include_str!("../../../contracts/jellyfin-openapi-12.1.0.json"),
        ] {
            let spec: serde_json::Value = serde_json::from_str(spec).expect("contract");
            for (path, operations) in spec["paths"].as_object().expect("paths") {
                for (method, operation) in operations.as_object().expect("operations") {
                    if operation["requestBody"]["content"]["application/json"].is_null() {
                        continue;
                    }
                    let operation = format!("{} {path}", method.to_ascii_uppercase());
                    if !rows.contains(&shape_of(&operation)) {
                        missing.push(operation);
                    }
                }
            }
        }
        // The ported plugins' routes outside the contract that are not a GET
        // (LDAP-Auth's) take a body, but Intro Skipper's `DisabledItems`
        // writes, its segment delete and restore, whose actions bind only the
        // route, and its settings reset and analysis re-check, whose actions
        // bind nothing; SmartLists' (and its user page's) delete, enable and disable bind only the route
        // and the query; a GET (JavaScript Injector's) takes none. Single
        // Sign-On is Ferrofin's own: it has no ASP.NET binder to copy, so its
        // body files no parameter entry.
        for (method, path, _) in
            crate::handlers::PLUGIN_ROUTES
                .iter()
                .filter(|(method, path, plugin)| {
                    *method != "get"
                        && *plugin != "sso"
                        && !matches!(
                            *path,
                            "/Intros/DisabledItems/{ItemId}"
                                | "/IntroSkipper/Configuration/Reset"
                                | "/Intros/RecheckAnalysis"
                                | "/Episode/{itemId}/Segments/{segmentId}/Restore"
                                | "/Plugins/SmartLists/{id}/enable"
                                | "/Plugins/SmartLists/{id}/disable"
                                | "/Plugins/SmartLists/{id}/refresh"
                                | "/Plugins/SmartLists/refresh"
                                | "/Plugins/SmartLists/refresh-direct"
                                | "/Plugins/SmartLists/Timer/Restart"
                                | "/Plugins/SmartLists/User/{id}/enable"
                                | "/Plugins/SmartLists/User/{id}/disable"
                                | "/Plugins/SmartLists/User/{id}/refresh"
                                | "/Plugins/SmartLists/User/refresh-direct"
                        )
                        && !(*method == "delete"
                            && *path == "/Episode/{itemId}/Segments/{segmentId}")
                        && !(*method == "delete"
                            && matches!(
                                *path,
                                "/Plugins/SmartLists/{id}" | "/Plugins/SmartLists/User/{id}"
                            ))
                })
        {
            let operation = format!("{} {path}", method.to_ascii_uppercase());
            if !rows.contains(&shape_of(&operation)) {
                missing.push(operation);
            }
        }
        assert!(missing.is_empty(), "no body table row: {missing:?}");
    }

    /// `METHOD /route` with the route reduced to its [`super::route_shape`].
    fn shape_of(operation: &str) -> String {
        let (method, path) = operation.split_once(' ').expect("METHOD /route");
        format!("{method} {}", super::route_shape(path))
    }

    #[test]
    fn wrappers_capture_the_inner_fields() {
        #[derive(serde::Deserialize)]
        struct Wrapper(#[allow(dead_code)] Parameters);
        assert_eq!(
            super::fields::<Option<Parameters>>(),
            super::fields::<Parameters>()
        );
        assert_eq!(super::fields::<Wrapper>(), super::fields::<Parameters>());
        assert!(super::fields::<crate::handlers::hls::HlsQueryPub>().contains(&"videoCodec"));
    }

    #[test]
    fn matches_casing_renames_aliases_and_encoded_names() {
        for key in ["deviceId", "DeviceId", "DEVICEID", "deviceid", "%64eviceId"] {
            let uri = format!("/?{key}=a%2Bb%26c&IS4K=true").parse().unwrap();
            let query = Query::<Parameters>::try_from_uri(&uri).unwrap();
            assert_eq!(query.device_id.as_deref(), Some("a+b&c"));
            assert_eq!(query.is_4k, Some(true));
        }
    }

    #[test]
    fn groups_alias_case_variants_before_binding() {
        let uri = "/?DeviceId=a&deviceid=b&deviceId=c".parse().unwrap();
        let query = Query::<Parameters>::try_from_uri(&uri).unwrap();
        assert_eq!(query.device_id.as_deref(), Some("a"));
    }

    #[test]
    fn raw_pairs_keep_names_values_and_repetitions() {
        let uri = "/?a=1&A=2&a=3".parse().unwrap();
        let query = Query::<Vec<(String, String)>>::try_from_uri(&uri).unwrap();
        assert_eq!(
            query.0,
            [
                ("a".into(), "1".into()),
                ("A".into(), "2".into()),
                ("a".into(), "3".into())
            ]
        );
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Mixed {
        name: Option<String>,
        limit: Option<i32>,
        recursive: Option<bool>,
        #[serde(
            default,
            deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
        )]
        user_id: Option<uuid::Uuid>,
        fields: Option<String>,
        genres: Option<String>,
    }

    impl super::QueryParameters for Mixed {
        const COLLECTIONS: &'static [(&'static str, char)] = &[("fields", ','), ("genres", '|')];
    }

    fn mixed(query: &str) -> Result<Query<Mixed>, super::QueryRejection> {
        Query::try_from_uri(&format!("/?{query}").parse().unwrap())
    }

    #[test]
    fn first_scalar_wins_in_wire_order_including_empty_and_encoded_values() {
        // An empty or whitespace-only first value is `null`, not "" —
        // `SimpleTypeModelBinder`'s `ConvertEmptyStringToNull` (measured on a
        // live Jellyfin 12.2: `?recursive=`, `?limit=`, `?isFavorite=` are 200
        // and unfiltered).
        for (query, expected) in [
            ("name=a&name=b&name=c", Some("a")),
            ("NAME=b&name=a", Some("b")),
            ("name=&NAME=second", None),
            ("name&name=second", None),
            ("name=%20&name=second", None),
            ("name=a,b&name=c", Some("a,b")),
            ("name=a%2Cb&NAME=c", Some("a,b")),
            ("na%6De=a%26b%3Dc%2Bd&name=second", Some("a&b=c+d")),
            ("name=a+b&name=second", Some("a b")),
            ("name=%252C&name=second", Some("%2C")),
            ("unknown=x&NAME=%C3%A9&name=second&unknown=y", Some("é")),
        ] {
            assert_eq!(mixed(query).unwrap().name.as_deref(), expected, "{query}");
        }
    }

    #[test]
    fn typed_scalars_ignore_invalid_later_values_but_reject_an_invalid_first() {
        let id = uuid::Uuid::from_u128(19);
        let query = mixed(&format!(
            "limit=7&LIMIT=nope&recursive=true&RECURSIVE=nope&userId={id}&USERID=nope"
        ))
        .unwrap();
        assert_eq!(query.limit, Some(7));
        assert_eq!(query.recursive, Some(true));
        assert_eq!(query.user_id, Some(id));
        for bad in [
            "limit=nope&LIMIT=7",
            "recursive=nope&recursive=true",
            "userId=nope&userId=00000000-0000-0000-0000-000000000019",
        ] {
            assert!(mixed(bad).is_err(), "{bad}");
        }
        assert_eq!(
            mixed(&format!("userId=&USERID={id}")).unwrap().user_id,
            None
        );
    }

    #[test]
    fn comma_and_pipe_collections_keep_all_occurrences_beside_scalars() {
        let query = mixed("fields=A%2CB&FIELDS=C&fields=D&genres=News%2CSport&GENRES=Drama&name=first&NAME=second").unwrap();
        assert_eq!(query.fields.as_deref(), Some("A,B,C,D"));
        assert_eq!(query.genres.as_deref(), Some("News,Sport|Drama"));
        assert_eq!(query.name.as_deref(), Some("first"));
        let query = mixed("fields=&fields=A&fields=&genres=&genres=Drama").unwrap();
        assert_eq!(query.fields.as_deref(), Some(",A,"));
        assert_eq!(query.genres.as_deref(), Some("|Drama"));
    }

    #[test]
    fn unchanged_queries_and_unknown_parameters_keep_the_fast_path() {
        let fields = super::fields::<Mixed>();
        for query in [
            "",
            "name=a,b",
            "limit=7&fields=A%2CB",
            "unknown=a&unknown=b",
            "flag&&",
        ] {
            assert_eq!(
                super::normalize(query, fields, Mixed::COLLECTIONS, Mixed::SINGLE_VALUED),
                None,
                "{query}"
            );
        }
        let query = mixed("").unwrap();
        assert_eq!(query.name, None);
        assert_eq!(query.fields, None);
    }

    /// A single-valued member binds only when its key is given once
    /// (`LegacyDateTimeModelBinder`'s `Values.Count == 1`): repeated, in any
    /// case, it is dropped, and the other members bind as before.
    #[test]
    fn a_repeated_single_valued_member_is_dropped() {
        let fields = super::fields::<Mixed>();
        let normalize = |query| super::normalize(query, fields, Mixed::COLLECTIONS, &["name"]);
        assert_eq!(normalize("name=a&limit=7"), None);
        assert_eq!(
            normalize("name=a&NAME=b&limit=7&limit=8").as_deref(),
            Some("limit=7")
        );
        assert_eq!(
            normalize("Name=a&fields=A&fields=B").as_deref(),
            Some("name=a&fields=A,B")
        );
    }

    #[test]
    fn normalization_handles_queries_at_the_uri_size_limit() {
        let prefix = "/?NAME&fields&genres&unknown=";
        let uri = format!("{prefix}{}", "x".repeat(65_534 - prefix.len()))
            .parse()
            .unwrap();
        let query = Query::<Mixed>::try_from_uri(&uri).unwrap();
        // Bare keys carry empty values, which bind as `null`.
        assert_eq!(query.name.as_deref(), None);
        assert_eq!(query.fields.as_deref(), None);
        assert_eq!(query.genres.as_deref(), None);
    }

    #[test]
    fn encoded_names_and_values_are_decoded_exactly_once() {
        #[derive(Debug, serde::Deserialize)]
        struct Encoded {
            #[serde(rename = "a+b&c=d %")]
            value: String,
        }
        impl QueryParameters for Encoded {
            const COLLECTIONS: &'static [(&'static str, char)] = &[];
        }
        let uri = "/?a%2Bb%26c%3Dd+%25=first%2526&a%2Bb%26c%3Dd%20%25=second"
            .parse()
            .unwrap();
        assert_eq!(
            Query::<Encoded>::try_from_uri(&uri).unwrap().value,
            "first%26"
        );
        for (query, expected) in [
            ("na%256De=ignored&name=first&NAME=second", "first"),
            ("name%=ignored&NAME=first&name=second", "first"),
            ("name=bad%ZZ%4&name=second", "bad%ZZ%4"),
            ("name=%FF&name=second", "\u{fffd}"),
        ] {
            assert_eq!(mixed(query).unwrap().name.as_deref(), Some(expected));
        }
    }

    /// The rejection is ASP.NET's `ValidationProblemDetails`, byte for byte
    /// but for the `traceId`: every failing member, keyed in model-state
    /// order, each value quoted with every non-empty value of its key and
    /// escaped as `System.Text.Json` escapes it (measured on Jellyfin 12.4,
    /// `GET /Items?limit=abc&LIMIT=7`, `?limit=a'b<c&d"eé`).
    #[tokio::test]
    async fn a_rejection_is_aspnets_problem_document_naming_every_member() {
        use axum::response::IntoResponse;

        const PREFIX: &str = r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.1","title":"One or more validation errors occurred.","status":400,"errors":"#;
        for (input, errors) in [
            (
                "LIMIT=bad&limit=7",
                r#"{"limit":["The value \u0027bad,7\u0027 is not valid."]}"#,
            ),
            (
                "RECURSIVE=maybe&recursive=true",
                r#"{"recursive":["The value \u0027maybe,true\u0027 is not valid."]}"#,
            ),
            (
                "USERID=invalid&userId=",
                r#"{"userId":["The value \u0027invalid\u0027 is not valid."]}"#,
            ),
            (
                "limit=a%27b%3Cc%26d%22e%C3%A9",
                r#"{"limit":["The value \u0027a\u0027b\u003Cc\u0026d\u0022e\u00E9\u0027 is not valid."]}"#,
            ),
            // Wire order is not the document's: length, then name.
            (
                "recursive=maybe&userId=x&limit=bad&name=ok",
                concat!(
                    r#"{"limit":["The value \u0027bad\u0027 is not valid."],"#,
                    r#""userId":["The value \u0027x\u0027 is not valid."],"#,
                    r#""recursive":["The value \u0027maybe\u0027 is not valid."]}"#
                ),
            ),
        ] {
            let response = mixed(input).unwrap_err().into_response();
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            assert_eq!(
                response.headers()[axum::http::header::CONTENT_TYPE],
                "application/json; charset=utf-8"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            let (document, trace_id) = body
                .rsplit_once(r#","traceId":""#)
                .unwrap_or_else(|| panic!("{input}: {body}"));
            assert_eq!(document, format!("{PREFIX}{errors}"), "{input}");
            // `00-<trace>-<span>-<flags>`, as `Activity.Id` is written.
            let parts: Vec<&str> = trace_id.trim_end_matches("\"}").split('-').collect();
            assert_eq!(
                parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
                [2, 32, 16, 2],
                "{trace_id}"
            );
        }
    }

    /// A member the DTO cannot do without, absent and not in the tables,
    /// is `[Required]`'s complaint.
    #[test]
    fn a_member_the_dto_requires_is_required() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        #[allow(dead_code)]
        struct Strict {
            item_id: uuid::Uuid,
            limit: Option<i32>,
        }
        impl QueryParameters for Strict {
            const COLLECTIONS: &'static [(&'static str, char)] = &[];
        }
        let rejection = Query::<Strict>::try_from_uri(&"/?limit=x".parse().unwrap()).unwrap_err();
        assert_eq!(
            rejection.0,
            [("limit".to_owned(), "The value 'x' is not valid.".to_owned())]
        );
        let rejection = Query::<Strict>::try_from_uri(&"/?limit=1".parse().unwrap()).unwrap_err();
        assert_eq!(
            rejection.0,
            [(
                "itemId".to_owned(),
                "The itemId field is required.".to_owned()
            )]
        );
        assert_eq!(
            rejection.to_string(),
            "invalid query; itemId: The itemId field is required."
        );
    }

    #[tokio::test]
    async fn extraction_preserves_the_original_uri_for_raw_consumers() {
        use axum::extract::FromRequestParts;
        let uri = "/?NAME=first&name=second&fields=A&FIELDS=B";
        let (mut parts, ()) = axum::http::Request::builder()
            .uri(uri)
            .body(())
            .unwrap()
            .into_parts();
        let query = Query::<Mixed>::from_request_parts(&mut parts, &())
            .await
            .unwrap();
        assert_eq!(query.name.as_deref(), Some("first"));
        assert_eq!(query.fields.as_deref(), Some("A,B"));
        assert_eq!(parts.uri.to_string(), uri);
    }
}
