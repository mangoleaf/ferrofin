//! Route-table plumbing: the shared `not_implemented` stub and the axum-path
//! normalization that lets every vendored Jellyfin path register on axum 0.8.
//!
//! Two of Jellyfin's path conventions don't fit axum's `matchit` router, so the
//! vendored path is normalized to an equivalent axum pattern before it is
//! registered. The transform is captured in `to_axum_path` and reused by both
//! the router builder and the contract-superset test, so they can never drift.

use axum::extract::{FromRequestParts, RawPathParams, Request};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use crate::contract_routes::VENDORED_ROUTES;
use crate::error::ApiError;

/// The shared handler for every contract route that has no ported handler yet.
///
/// Returns `501 Not Implemented`, so a known route never surprises a client
/// with a `404`. Every operation in today's contract has a real handler, so no
/// route serves this; it covers a contract route added without one.
///
pub async fn not_implemented() -> impl IntoResponse {
    ApiError::NotImplemented
}

/// Rewrites a vendored Jellyfin path into an equivalent axum 0.8 route pattern.
///
/// Two normalizations are applied, both structure-preserving (they change only
/// how a segment is *captured*, never which URLs match):
///
/// 1. **One parameter per segment.** axum's router rejects a segment holding
///    more than one placeholder (or a placeholder next to a literal), e.g.
///    `{segmentId}.{container}`. Such a segment collapses to a single capture of
///    its first placeholder (`{segmentId}`), which still matches the whole
///    segment; the handler parses the trailing literal itself.
/// 2. **Positional parameter-name agreement.** axum keys its route tree on the
///    parameter *name* at each position, so two vendored paths that differ only
///    in a placeholder's name at the same position (e.g.
///    `/MediaSegmentsApi/{itemId}` vs `/MediaSegmentsApi/{segmentId}`) would
///    conflict. Every placeholder at a given position is renamed to the
///    first name seen there, using `canon` as the running position → name map.
///
/// Jellyfin's `{itemId}` maps directly to axum `{itemId}`; case-sensitive
/// literal segments are preserved verbatim.
fn to_axum_path(path: &str, canon: &mut BTreeMap<String, String>) -> String {
    let mut prefix_key = String::new();
    let mut out = String::new();
    for segment in path.split('/') {
        // The empty leading segment (before the first '/') becomes the leading
        // '/' of the output; skip re-emitting a '/' for it.
        if !out.is_empty() || !segment.is_empty() {
            out.push('/');
        }
        if is_param_segment(segment) {
            // First placeholder name in this segment (guaranteed present).
            let first = segment
                .split(['{', '}'])
                .nth(1)
                .expect("param segment has a placeholder");
            prefix_key.push_str("/{}");
            let name = canon
                .entry(prefix_key.clone())
                .or_insert_with(|| first.to_owned());
            out.push('{');
            out.push_str(name);
            out.push('}');
        } else {
            prefix_key.push('/');
            prefix_key.push_str(segment);
            out.push_str(segment);
        }
    }
    out
}

/// Whether a path segment contains at least one `{placeholder}`.
fn is_param_segment(segment: &str) -> bool {
    segment.contains('{')
}

/// Normalizes a single Jellyfin contract path into its axum route pattern,
/// using the same positional param-name canonicalization the whole table uses.
///
/// This is the standalone entry point the contract-superset test calls to check
/// that each vendored path maps into [`axum_routes`]. It seeds the canonical
/// name map from the full vendored table first, so a path's params are renamed
/// consistently with how the router registered them (the first name seen at each
/// position across the *whole* table wins, not just within this one path).
#[must_use]
pub fn normalize_contract_path(path: &str) -> String {
    let mut canon = canonical_name_map();
    to_axum_path(path, &mut canon)
}

/// Builds the position → canonical-name map by replaying the full vendored table
/// in its declared order, so lookups match the router's registration exactly.
fn canonical_name_map() -> BTreeMap<String, String> {
    let mut canon: BTreeMap<String, String> = BTreeMap::new();
    for (_, path) in VENDORED_ROUTES {
        let _ = to_axum_path(path, &mut canon);
    }
    canon
}

/// The normalized axum route table derived from the vendored contract.
///
/// Applies `to_axum_path` to every vendored path and de-duplicates the
/// resulting `(method, axum_path)` pairs. Two vendored paths can normalize to the
/// same axum path (different methods on what becomes one pattern); the router
/// registers each `(method, path)` once. Order is deterministic (sorted).
#[must_use]
pub fn axum_routes() -> Vec<(&'static str, String)> {
    let mut canon: BTreeMap<String, String> = BTreeMap::new();
    // De-dup via a set keyed on the normalized `(axum_path, method)` pair.
    let mut seen: BTreeSet<(String, &'static str)> = BTreeSet::new();
    for (method, path) in VENDORED_ROUTES {
        let axum_path = to_axum_path(path, &mut canon);
        seen.insert((axum_path, method));
    }
    seen.into_iter()
        .map(|(path, method)| (method, path))
        .collect()
}

/// One segment of a registered route: a literal path component (in its canonical
/// case) or a captured parameter.
enum Seg {
    /// A literal segment, e.g. `Localization` — matched case-insensitively.
    Literal(String),
    /// A single-segment parameter, e.g. `{itemId}` — matches any one non-empty
    /// segment.
    Param,
    /// A catch-all parameter, e.g. `{*path}` — matches one or more remaining
    /// segments.
    Wildcard,
}

/// The registered routes, parsed into segments, for case-insensitive matching.
///
/// A path is looked up by its first segment and its segment count, which narrows
/// the table to the few routes sharing both, so the lookup that runs on every
/// request is a binary search rather than a walk of the table. The search
/// compares case-insensitively, so the path needs no lowercased copy.
struct RouteIndex {
    /// Every route, in table order. Where two routes fit a path the earlier
    /// one wins, which makes a literal outrank a parameter at the same
    /// position: [`registered_paths`] sorts by path, and `{` sorts after every
    /// letter.
    routes: Vec<Vec<Seg>>,
    /// `(first literal lowercased, segment count, index into routes)`, sorted.
    keyed: Vec<(String, usize, usize)>,
    /// The routes that key cannot find, as indices into `routes`: a parameter
    /// in first position, or a catch-all, whose segment count varies.
    unkeyed: Vec<usize>,
}

impl RouteIndex {
    /// Indexes `paths`, given in table order; a repeat is dropped.
    fn new(paths: impl IntoIterator<Item = String>) -> Self {
        let mut seen = BTreeSet::new();
        let mut routes = Vec::new();
        for path in paths {
            if !seen.insert(path.clone()) {
                continue;
            }
            let route: Vec<Seg> = segments(&path)
                .map(|s| {
                    if s.starts_with("{*") {
                        Seg::Wildcard
                    } else if s.starts_with('{') {
                        Seg::Param
                    } else {
                        Seg::Literal(s.to_owned())
                    }
                })
                .collect();
            routes.push(route);
        }
        let mut keyed = Vec::new();
        let mut unkeyed = Vec::new();
        for (index, route) in routes.iter().enumerate() {
            match route.first() {
                Some(Seg::Literal(head)) if !matches!(route.last(), Some(Seg::Wildcard)) => {
                    keyed.push((head.to_ascii_lowercase(), route.len(), index));
                }
                _ => unkeyed.push(index),
            }
        }
        keyed.sort_unstable();
        Self {
            routes,
            keyed,
            unkeyed,
        }
    }

    /// The first route in table order that `path` fits.
    fn find(&self, path: &str) -> Option<&[Seg]> {
        let head = segments(path).next().unwrap_or_default();
        let count = segments(path).count();
        let order = |(key, len, _): &(String, usize, usize)| {
            case_insensitive_order(key, head).then(len.cmp(&count))
        };
        let start = self.keyed.partition_point(|key| order(key).is_lt());
        let end = self.keyed.partition_point(|key| order(key).is_le());
        self.keyed[start..end]
            .iter()
            .map(|&(_, _, index)| index)
            .chain(self.unkeyed.iter().copied())
            .filter(|&index| fits(&self.routes[index], path))
            .min()
            .map(|index| self.routes[index].as_slice())
    }

    /// [`canonicalize_path`] over this table.
    fn canonicalize(&self, path: &str) -> Option<String> {
        let route = self.find(path)?;
        // A catch-all's tail belongs to its handler and passes on byte for byte.
        let (head, tail) = match route.split_last() {
            Some((Seg::Wildcard, prefix)) => split_after(path, prefix.len()),
            _ => (path, ""),
        };
        if spells(head, canonical_segments(route, head)) {
            return None;
        }
        let mut rebuilt = String::with_capacity(path.len());
        for segment in canonical_segments(route, head) {
            rebuilt.push('/');
            rebuilt.push_str(segment);
        }
        rebuilt.push_str(tail);
        Some(rebuilt)
    }
}

/// `path` split after its first `count` segments, none of them empty.
fn split_after(path: &str, count: usize) -> (&str, &str) {
    let mut rest = path;
    for _ in 0..count {
        // `fits` left no empty segment before a catch-all, so one `/` leads each.
        let segment = rest.strip_prefix('/').unwrap_or(rest);
        rest = &segment[segment.find('/').unwrap_or(segment.len())..];
    }
    path.split_at(path.len() - rest.len())
}

/// The segments of `path` as ASP.NET's router reads them (`FastPathTokenizer`):
/// each `/` after the leading one starts a segment, an empty one included,
/// except that a single trailing `/` adds none.
fn segments(path: &str) -> impl Iterator<Item = &str> {
    let rest = path.strip_prefix('/').unwrap_or(path);
    (!rest.is_empty())
        .then(|| rest.strip_suffix('/').unwrap_or(rest).split('/'))
        .into_iter()
        .flatten()
}

/// Orders `a` and `b` by their ASCII-lowercased bytes: `Equal` exactly when
/// [`str::eq_ignore_ascii_case`] holds.
fn case_insensitive_order(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
}

/// Whether `path` fits `route`: every literal in any case, one non-empty
/// segment per parameter (ASP.NET's router matches none to an empty one), and
/// a non-empty remainder for a catch-all (axum matches no empty one).
fn fits(route: &[Seg], path: &str) -> bool {
    let mut incoming = segments(path);
    for seg in route {
        match (seg, incoming.next()) {
            (Seg::Wildcard, Some(_)) => return true,
            (Seg::Param, Some(segment)) if !segment.is_empty() => {}
            (Seg::Literal(literal), Some(segment)) if segment.eq_ignore_ascii_case(literal) => {}
            _ => return false,
        }
    }
    incoming.next().is_none()
}

/// The segments of `path`, which fits `route` up to any catch-all (the caller
/// passes on a catch-all's tail itself), with the route's literals in their
/// registered case and parameter values as sent.
fn canonical_segments<'a>(route: &'a [Seg], path: &'a str) -> impl Iterator<Item = &'a str> {
    let mut incoming = segments(path);
    let mut route = route.iter();
    std::iter::from_fn(move || match route.next()? {
        Seg::Literal(literal) => {
            incoming.next();
            Some(literal.as_str())
        }
        Seg::Param => incoming.next(),
        Seg::Wildcard => None,
    })
}

/// Whether `path` is exactly `/`, then `spelled` joined by `/`.
fn spells<'a>(path: &str, spelled: impl Iterator<Item = &'a str>) -> bool {
    let mut rest = path;
    for segment in spelled {
        let Some(after) = rest
            .strip_prefix('/')
            .and_then(|tail| tail.strip_prefix(segment))
        else {
            return false;
        };
        rest = after;
    }
    rest.is_empty()
}

/// Rewrites a request path so its route **literals** match the registered routes
/// case-insensitively — Jellyfin/ASP.NET routing is case-insensitive, axum is not,
/// and clients (including jellyfin-web) call some paths in non-canonical case.
///
/// Only literal segments are re-cased; parameter values (item ids, names, …) are
/// preserved verbatim, and so is a catch-all's tail, byte for byte. A path with
/// an empty segment (`//`) before any catch-all fits no route, as in ASP.NET's
/// router, so it is passed on as sent and finds none (gl-1675). Returns
/// `Some(canonical)` when a differently-cased match is found, or `None` when
/// the path is already canonical or matches no API route
/// (so `/web/*` assets, health, and unknown paths pass through untouched — their
/// case is significant).
///
/// This runs on every request, so an answer of `None` allocates nothing.
#[must_use]
pub fn canonicalize_path(path: &str) -> Option<String> {
    static INDEX: OnceLock<RouteIndex> = OnceLock::new();
    INDEX
        .get_or_init(|| RouteIndex::new(registered_paths()))
        .canonicalize(path)
}

/// Answers `404` for a route value axum bound from an empty segment, as an
/// unmatched path is answered. ASP.NET's router matches no endpoint to an
/// empty segment, but axum's binds an empty value to a parameter followed by
/// `/` (`/Sessions//Playing/Pause`). A catch-all never binds an empty value,
/// so its tail stays its handler's, slashes and all (gl-1675).
pub(crate) async fn refuse_empty_route_values(request: Request, next: Next) -> Response {
    // Only a path holding `//` can bind one: the rest pass without a lookup.
    if !request.uri().path().contains("//") {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    let bound_empty = RawPathParams::from_request_parts(&mut parts, &())
        .await
        .is_ok_and(|params| params.iter().any(|(_, value)| value.is_empty()));
    if bound_empty {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(Request::from_parts(parts, body)).await
}

/// Every route path, sorted: the contract's, the ported plugins' own and
/// the handlers' others. A case-variant spelling a handler also registers
/// (`/web/configurationpage`) needs no entry: its contract spelling stands for it.
fn registered_paths() -> BTreeSet<String> {
    let plugin = crate::handlers::PLUGIN_ROUTES
        .iter()
        .map(|(_, path, _)| *path);
    axum_routes()
        .into_iter()
        .map(|(_, path)| path)
        .chain(
            plugin
                .chain(crate::handlers::UNLISTED_ROUTES.iter().copied())
                .map(str::to_owned),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        RouteIndex, VENDORED_ROUTES, axum_routes, canonicalize_path, registered_paths, to_axum_path,
    };
    use std::collections::BTreeMap;

    fn one(path: &str) -> String {
        to_axum_path(path, &mut BTreeMap::new())
    }

    #[test]
    fn canonicalize_recases_route_literals() {
        assert_eq!(
            canonicalize_path("/Localization/cultures").as_deref(),
            Some("/Localization/Cultures")
        );
        assert_eq!(
            canonicalize_path("/localization/options").as_deref(),
            Some("/Localization/Options")
        );
        assert_eq!(
            canonicalize_path("/SYSTEM/INFO/PUBLIC").as_deref(),
            Some("/System/Info/Public")
        );
    }

    #[test]
    fn canonicalize_recases_a_ported_plugins_own_routes() {
        // The LDAP-Auth settings page calls `ldap/TestServerBind`.
        assert_eq!(
            canonicalize_path("/ldap/TestServerBind").as_deref(),
            Some("/Ldap/TestServerBind")
        );
        assert_eq!(
            canonicalize_path("/LDAP/testserverbind").as_deref(),
            Some("/Ldap/TestServerBind")
        );
        assert_eq!(canonicalize_path("/Ldap/TestServerBind"), None);
        // And the filter test and user search, which it calls the same way.
        assert_eq!(
            canonicalize_path("/ldap/TestLdapFilters").as_deref(),
            Some("/Ldap/TestLdapFilters")
        );
        assert_eq!(
            canonicalize_path("/ldap/LdapUserSearch").as_deref(),
            Some("/Ldap/LdapUserSearch")
        );
    }

    #[test]
    fn canonicalize_recases_the_javascript_injector_routes_but_not_a_file_name() {
        // ASP.NET matches every route ignoring case; the file name is a route
        // value and keeps its case.
        assert_eq!(
            canonicalize_path("/javascriptinjector/VENDOR/CodeMirror.min.js").as_deref(),
            Some("/JavaScriptInjector/vendor/CodeMirror.min.js")
        );
        assert_eq!(
            canonicalize_path("/javascriptinjector/configuration/configpage.css").as_deref(),
            Some("/JavaScriptInjector/Configuration/configPage.css")
        );
        assert_eq!(
            canonicalize_path("/javascriptinjector/PUBLIC.JS").as_deref(),
            Some("/JavaScriptInjector/public.js")
        );
        assert_eq!(
            canonicalize_path("/JAVASCRIPTINJECTOR/private.js").as_deref(),
            Some("/JavaScriptInjector/private.js")
        );
        assert_eq!(
            canonicalize_path("/JavaScriptInjector/vendor/codemirror.min.js"),
            None
        );
    }

    /// Routes a handler registers outside the contract, such as the obsolete
    /// ones upstream leaves out of its OpenAPI document, are matched ignoring
    /// case like every ASP.NET route.
    #[test]
    fn canonicalize_recases_routes_outside_the_contract() {
        for (path, expected) in [
            ("/users/AbC/items", "/Users/AbC/Items"),
            ("/users/AbC/views", "/Users/AbC/Views"),
            ("/USERS/AbC/ITEMS/LATEST", "/Users/AbC/Items/Latest"),
            (
                "/users/AbC/items/DeF/userdata",
                "/Users/AbC/Items/DeF/UserData",
            ),
            ("/ferrofin/settings", "/Ferrofin/Settings"),
            ("/Socket", "/socket"),
            ("/EmbyWebSocket", "/embywebsocket"),
            // A plugin's page tail is its own: case, slashes and all.
            ("/plugins/AbC/WEB/Page.JS", "/Plugins/AbC/web/Page.JS"),
            ("/plugins/AbC/web/Dir/", "/Plugins/AbC/web/Dir/"),
            ("/plugins/AbC/web/a//B", "/Plugins/AbC/web/a//B"),
            // Not the contract's `/Plugins/{pluginId}/{version}/Image`: axum prefers `web`.
            ("/plugins/AbC/web/image", "/Plugins/AbC/web/image"),
        ] {
            assert_eq!(canonicalize_path(path).as_deref(), Some(expected), "{path}");
        }
        for path in ["/Plugins/AbC/web/Dir/", "/Plugins/AbC/web/a//B"] {
            assert_eq!(canonicalize_path(path), None, "{path}");
        }
    }

    /// Every path a handler registers is in the case-insensitive index:
    /// `UNLISTED_ROUTES` names each one outside the contract and
    /// `PLUGIN_ROUTES`, and each of its rows is registered.
    #[test]
    fn every_registered_path_is_matched_ignoring_case() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/handlers");
        let mut files: Vec<std::path::PathBuf> = vec![format!("{dir}.rs").into()];
        // A handler module's children (`handlers/sso/links.rs`) register routes too.
        let mut dirs = vec![std::path::PathBuf::from(dir)];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).expect("handlers dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        let mut registered = std::collections::BTreeSet::new();
        for file in files {
            let source = std::fs::read_to_string(&file).expect("handler source");
            for call in source.split(".route(").skip(1) {
                let literal = call.trim_start().strip_prefix('"').unwrap_or_else(|| {
                    panic!("{}: a route's path must be a literal", file.display())
                });
                registered.insert(literal.split('"').next().unwrap_or_default().to_owned());
            }
        }
        // The registered spelling, with its parameter values as uppercased.
        let expected = |path: &str| filled(path).replace("AbC-123", "ABC-123");
        for path in &registered {
            let found = canonicalize_path(&filled(path).to_ascii_uppercase());
            // `/web/configurationpage` re-cases to its contract spelling.
            assert!(
                registered
                    .iter()
                    .any(|other| other.eq_ignore_ascii_case(path)
                        && found.as_deref() == Some(expected(other).as_str())),
                "{path} is registered but not matched ignoring case (got {found:?}): \
                 add it to handlers::UNLISTED_ROUTES"
            );
        }
        for path in crate::handlers::UNLISTED_ROUTES {
            assert!(
                registered.contains(*path),
                "UNLISTED_ROUTES row {path} is not registered by a handler"
            );
        }
    }

    #[test]
    fn canonicalize_preserves_parameter_values() {
        // The `{itemId}` value keeps its exact case; only the `Images` literal is recased.
        assert_eq!(
            canonicalize_path("/items/AbC-123/images").as_deref(),
            Some("/Items/AbC-123/Images")
        );
    }

    /// An empty segment fits no route wherever it sits, as in ASP.NET's
    /// router, whose tokenizer keeps it and matches no literal or parameter to
    /// it. So the path is passed on as sent and finds none. A lone trailing `/`
    /// is no segment, and a catch-all's tail is its handler's (gl-1675).
    #[test]
    fn an_empty_segment_fits_no_route() {
        for path in [
            "/System//Info/Public",
            "//System/Info/Public",
            "/system/info/public//",
            "/Items//Similar",
            "/Items//",
            "/Users//Items",
            "/plugins//web/Page.js",
        ] {
            assert_eq!(canonicalize_path(path), None, "{path}");
        }
        assert_eq!(
            canonicalize_path("/system/info/public/").as_deref(),
            Some("/System/Info/Public")
        );
        assert_eq!(
            canonicalize_path("/plugins/AbC/web//Page.js").as_deref(),
            Some("/Plugins/AbC/web//Page.js")
        );
    }

    /// axum binds an empty value to a parameter followed by `/`; the route
    /// layer answers that `404`, as ASP.NET's router does. A catch-all binds
    /// none, so its tail is its handler's, slashes and all (gl-1675).
    #[tokio::test]
    async fn an_empty_route_value_is_not_found() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use axum::routing::get;
        use tower::ServiceExt;

        let app = axum::Router::new()
            .route(
                "/Sessions/{sessionId}/Playing/{command}",
                axum::routing::post(|| async { "reached" }),
            )
            .route(
                "/Plugins/{pluginId}/web/{*path}",
                get(|| async { "reached" }),
            )
            .route_layer(axum::middleware::from_fn(super::refuse_empty_route_values));
        // The layer wraps a route's method fallback too, so a method the route
        // lacks is 404 at an empty segment, not 405, as in ASP.NET.
        for (method, path, expected) in [
            ("POST", "/Sessions/s1/Playing/Pause", StatusCode::OK),
            ("POST", "/Sessions//Playing/Pause", StatusCode::NOT_FOUND),
            (
                "GET",
                "/Sessions/s1/Playing/Pause",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            ("GET", "/Sessions//Playing/Pause", StatusCode::NOT_FOUND),
            ("GET", "/Plugins/p/web/Page.js", StatusCode::OK),
            ("GET", "/Plugins/p/web//Page.js", StatusCode::OK),
            ("GET", "/Plugins/p/web/a//b", StatusCode::OK),
            ("GET", "/Plugins//web/Page.js", StatusCode::NOT_FOUND),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{method} {path}");
        }
    }

    #[test]
    fn canonicalize_returns_none_for_canonical_or_non_api() {
        assert_eq!(canonicalize_path("/Localization/Cultures"), None); // already canonical
        assert_eq!(canonicalize_path("/web/index.html"), None); // static asset, not an API route
        assert_eq!(canonicalize_path("/definitely/not/a/route"), None);
    }

    /// What [`canonicalize_path`] answered when it walked the whole table, the
    /// first matching route winning: the oracle for the indexed lookup.
    fn table_walk(routes: &[Vec<String>], path: &str) -> Option<String> {
        // ASP.NET's segments: an empty one kept, a single trailing `/` none.
        let rest = path.strip_prefix('/').unwrap_or(path);
        let incoming: Vec<&str> = if rest.is_empty() {
            Vec::new()
        } else {
            rest.strip_suffix('/').unwrap_or(rest).split('/').collect()
        };
        for pattern in routes {
            if incoming.len() != pattern.len() {
                continue;
            }
            let literals_match = pattern.iter().enumerate().all(|(i, seg)| {
                if seg.starts_with('{') {
                    !incoming[i].is_empty()
                } else {
                    incoming[i].eq_ignore_ascii_case(seg)
                }
            });
            if !literals_match {
                continue;
            }
            let mut rebuilt = String::with_capacity(path.len());
            for (i, seg) in pattern.iter().enumerate() {
                rebuilt.push('/');
                rebuilt.push_str(if seg.starts_with('{') {
                    incoming[i]
                } else {
                    seg
                });
            }
            return (rebuilt != path).then_some(rebuilt);
        }
        None
    }

    /// The router's patterns in table order, split into segments.
    fn route_table() -> Vec<Vec<String>> {
        registered_paths()
            .into_iter()
            .map(|path| {
                path.split('/')
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .collect()
    }

    /// `path` with every `{placeholder}` replaced by a value.
    fn filled(path: &str) -> String {
        let mut out = String::with_capacity(path.len());
        let mut rest = path;
        while let Some((head, tail)) = rest.split_once('{') {
            out.push_str(head);
            out.push_str("AbC-123");
            rest = tail.split_once('}').map_or("", |(_, after)| after);
        }
        out.push_str(rest);
        out
    }

    /// Every spelling a client could send for `path`, from the canonical one to
    /// the near misses that must find no route.
    fn spellings(path: &str) -> Vec<String> {
        let parent = path.rsplit_once('/').map_or("", |(head, _)| head);
        vec![
            path.to_owned(),
            path.to_ascii_lowercase(),
            path.to_ascii_uppercase(),
            format!("{path}/"),
            format!("{path}//"),
            format!("/{path}"),
            path.replacen('/', "//", 2),
            format!("{path}/extra"),
            parent.to_owned(),
            format!("{parent}/"),
        ]
    }

    /// Every contract path, in every spelling, canonicalizes exactly as the
    /// table walk did.
    #[test]
    fn every_contract_path_canonicalizes_as_the_table_walk_did() {
        let routes = route_table();
        for (_, path) in VENDORED_ROUTES {
            for spelling in spellings(&filled(path)) {
                assert_eq!(
                    canonicalize_path(&spelling),
                    table_walk(&routes, &spelling),
                    "{spelling}"
                );
            }
        }
    }

    /// Paths outside the contract: assets, whose case is significant, and what
    /// the table has no shape for.
    #[test]
    fn paths_outside_the_contract_canonicalize_as_the_table_walk_did() {
        let routes = route_table();
        for path in [
            "",
            "/",
            "//",
            "/web",
            "/web/",
            "/WEB/",
            "/web/index.html",
            "/WEB/index.html",
            "/web/Index.HTML",
            "/web/assets/img/banner-light.png",
            "/web/configurationpage",
            "/WEB/CONFIGURATIONPAGES",
            "/web/ConfigurationPage/extra",
            "/health",
            "/Health/",
            "/health/live",
            "/metrics",
            "/socket",
            "/Socket",
            "/api-docs/openapi.json",
            "/definitely/not/a/route",
            "/Itéms",
            "/ITÉMS/AbC-123",
            "/items/é/images",
            "/Items/%2F/Images",
            "no-leading-slash",
        ] {
            assert_eq!(canonicalize_path(path), table_walk(&routes, path), "{path}");
        }
    }

    /// Where a literal route and a parameter route both fit, the literal wins,
    /// whatever the case: the table lists it first.
    #[test]
    fn a_literal_route_outranks_a_parameter_at_the_same_position() {
        for (path, expected) in [
            ("/items/counts", "/Items/Counts"),
            ("/ITEMS/FILTERS2", "/Items/Filters2"),
            ("/users/me", "/Users/Me"),
            ("/users/public", "/Users/Public"),
        ] {
            assert_eq!(canonicalize_path(path).as_deref(), Some(expected), "{path}");
        }
    }

    /// A contract path spelled canonically is left alone, and the trailing
    /// slash a client adds to it is dropped.
    #[test]
    fn a_canonical_path_is_a_fixed_point_and_its_trailing_slash_is_dropped() {
        for (_, path) in VENDORED_ROUTES {
            let path = filled(path);
            assert_eq!(canonicalize_path(&path), None, "{path}");
            assert_eq!(
                canonicalize_path(&format!("{path}/")).as_deref(),
                Some(path.as_str()),
            );
        }
    }

    /// A route the key cannot describe is still found, and table order still
    /// decides between it and a keyed one.
    #[test]
    fn routes_outside_the_key_are_found_in_table_order() {
        let index = RouteIndex::new(
            ["/Alpha/Beta", "/Alpha/{*rest}", "/{id}/Gamma", "/Zeta"].map(str::to_owned),
        );
        for (path, expected) in [
            ("/alpha/beta", Some("/Alpha/Beta")),
            ("/alpha/other/Tail", Some("/Alpha/other/Tail")),
            ("/alpha", None),
            ("/Value/gamma", Some("/Value/Gamma")),
            ("/ZETA/", Some("/Zeta")),
            ("/Alpha/Tail", None),
            ("/Value/Gamma", None),
            ("/nothing/here/at-all", None),
        ] {
            assert_eq!(index.canonicalize(path).as_deref(), expected, "{path}");
        }
        // Both the catch-all and `/{id}/Gamma` fit this one; the catch-all is
        // earlier in the table, so it wins.
        assert_eq!(
            index.canonicalize("/alpha/gamma").as_deref(),
            Some("/Alpha/gamma")
        );
    }

    #[test]
    fn plain_path_is_unchanged() {
        assert_eq!(one("/System/Info"), "/System/Info");
        assert_eq!(one("/Users/{userId}/Items"), "/Users/{userId}/Items");
    }

    #[test]
    fn multi_param_segment_collapses_to_first_param() {
        assert_eq!(
            one("/Audio/{itemId}/hls1/{playlistId}/{segmentId}.{container}"),
            "/Audio/{itemId}/hls1/{playlistId}/{segmentId}"
        );
        assert_eq!(
            one("/Videos/{itemId}/Trickplay/{width}/{index}.jpg"),
            "/Videos/{itemId}/Trickplay/{width}/{index}"
        );
    }

    #[test]
    fn positional_param_names_are_unified() {
        let mut canon = BTreeMap::new();
        let a = to_axum_path("/MediaSegmentsApi/{itemId}", &mut canon);
        let b = to_axum_path("/MediaSegmentsApi/{segmentId}", &mut canon);
        assert_eq!(a, "/MediaSegmentsApi/{itemId}");
        assert_eq!(b, "/MediaSegmentsApi/{itemId}");
    }

    #[test]
    fn axum_routes_are_deduped_and_nonempty() {
        let routes = axum_routes();
        assert!(!routes.is_empty(), "{routes:?}");
        let mut sorted = routes.clone();
        sorted.dedup();
        assert_eq!(sorted.len(), routes.len(), "route table has duplicates");
    }
}
