//! Contract-wide guard: every typed query parameter binds its key ignoring
//! case, as ASP.NET's query value provider does.
//!
//! For every operation in the vendored spec, each query parameter the spec
//! types as an integer, number, boolean or uuid is sent alone with a value it
//! cannot parse (`zz`). Bound under the spec's own key, the query binder
//! answers ASP.NET's 400 problem document naming the member, under the spec's
//! own spelling, with "The value 'zz' is not valid.". The same request under
//! the PascalCase, lowercase and UPPERCASE key must name the same member: a
//! case-sensitive binder would ignore the unknown key and answer something
//! else.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::test_support::elevated_fake_state;
use serde_json::Value;
use tower::ServiceExt;

/// The query parameters the oracle compared when it was written (2026-10-07).
/// A lower count means parameters quietly stopped reaching the binder; raise
/// this when the contract or the handlers grow.
const MIN_PARAMS_CHECKED: usize = 750;

fn spec() -> Value {
    serde_json::from_str(include_str!(
        "../../../contracts/jellyfin-openapi-10.11.8.json"
    ))
    .expect("spec")
}

fn resolve<'a>(spec: &'a Value, schema: &'a Value) -> &'a Value {
    if let Some(r) = schema.get("$ref").and_then(Value::as_str) {
        let name = r.trim_start_matches("#/components/schemas/");
        return resolve(spec, &spec["components"]["schemas"][name]);
    }
    for wrapper in ["allOf", "oneOf", "anyOf"] {
        if let Some([only]) = schema
            .get(wrapper)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
        {
            return resolve(spec, only);
        }
    }
    schema
}

/// The operation's path with every `{param}` filled from its declared type.
fn concrete_path(path: &str, operation: &Value, spec: &Value) -> String {
    let mut out = path.to_owned();
    for param in operation
        .get("parameters")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if param.get("in").and_then(Value::as_str) != Some("path") {
            continue;
        }
        let name = param["name"].as_str().unwrap_or_default();
        let schema = resolve(spec, &param["schema"]);
        let first_enum = schema
            .get("enum")
            .and_then(Value::as_array)
            .and_then(|values| values.first())
            .and_then(Value::as_str);
        let value = match (
            schema.get("type").and_then(Value::as_str),
            schema.get("format").and_then(Value::as_str),
            first_enum,
        ) {
            (_, _, Some(variant)) => variant,
            (_, Some("uuid"), _) => "11111111111111111111111111111111",
            (Some("integer" | "number"), _, _) => "1",
            _ => "x",
        };
        let placeholder = format!("{{{name}}}");
        if let Some(at) = out
            .to_ascii_lowercase()
            .find(&placeholder.to_ascii_lowercase())
        {
            out.replace_range(at..at + placeholder.len(), value);
        }
    }
    out
}

/// The member a query rejection names and its complaints, if the response is
/// one naming a single member.
async fn rejected_member(router: &Router, method: &str, uri: &str) -> Option<(String, Value)> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    let router = router.clone();
    // A probe the binder accepts may reach a fake manager that panics
    // (`unimplemented!("fake")`): that is "not a rejection". Any other panic
    // fails the test.
    let response = match tokio::spawn(async move { router.oneshot(request).await }).await {
        Ok(response) => response.expect("response"),
        Err(e) => {
            let payload = e.into_panic();
            let fake = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .is_some_and(|m| m.contains("not implemented: fake"));
            if fake {
                return None;
            }
            std::panic::resume_unwind(payload);
        }
    };
    if response.status() != StatusCode::BAD_REQUEST {
        return None;
    }
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8_lossy(&bytes);
    // Another 400 (a handler's own) is not the binder's.
    let document: Value = serde_json::from_str(&text).ok()?;
    document.get("errors")?;
    // The whole document is ASP.NET's.
    let errors = ferrofin_api::test_support::query_problem_errors(&text);
    let [(member, complaints)] = errors.as_object()?.iter().collect::<Vec<_>>()[..] else {
        return None;
    };
    Some((member.clone(), complaints.clone()))
}

fn pascal(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_ascii_uppercase().to_string() + chars.as_str()
    })
}

#[tokio::test]
async fn every_typed_query_parameter_binds_ignoring_case() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info
            .payload_as_str()
            .is_some_and(|m| m.contains("not implemented: fake"))
        {
            return;
        }
        default_hook(info);
    }));
    let spec = spec();
    let router = create_router(elevated_fake_state());
    let (mut checked, mut skipped, mut misnamed) = (0, 0, Vec::new());
    for (path, item) in spec["paths"].as_object().expect("paths") {
        for (method, operation) in item.as_object().expect("path item") {
            // HEAD answers without a body to read the member from; its GET
            // twin binds the same query struct.
            if !matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                continue;
            }
            let method = method.to_uppercase();
            let base = concrete_path(path, operation, &spec);
            for param in operation
                .get("parameters")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if param.get("in").and_then(Value::as_str) != Some("query") {
                    continue;
                }
                let name = param["name"].as_str().expect("name");
                let schema = resolve(&spec, &param["schema"]);
                let typed = matches!(
                    schema.get("type").and_then(Value::as_str),
                    Some("integer" | "number" | "boolean")
                ) || schema.get("format").and_then(Value::as_str) == Some("uuid");
                if !typed {
                    continue;
                }
                // Every spelling must name THIS parameter's member, or none
                // may: a probe that names another member (a required field
                // the struct is missing, a path-less rejection) proves nothing.
                let mut named = Vec::new();
                for key in [
                    name.to_owned(),
                    pascal(name),
                    name.to_ascii_lowercase(),
                    name.to_ascii_uppercase(),
                ] {
                    // Upstream-required members ride along, or the probe would
                    // be refused for the missing one first.
                    let required =
                        ferrofin_api::test_support::required_query(&method, path, operation, name);
                    let uri = if required.is_empty() {
                        format!("{base}?{key}=zz")
                    } else {
                        format!("{base}?{key}=zz&{required}")
                    };
                    // ASP.NET keys the complaint by the parameter's own name,
                    // and quotes the value whatever the key's case.
                    let member = rejected_member(&router, &method, &uri)
                        .await
                        .filter(|(m, _)| m.eq_ignore_ascii_case(name))
                        .map(|(m, complaints)| {
                            if m != name {
                                misnamed.push(format!("{method} {path}: {m} for {name}"));
                            }
                            assert_eq!(
                                complaints,
                                serde_json::json!(["The value 'zz' is not valid."]),
                                "{method} {uri}"
                            );
                            m
                        });
                    named.push((key, member));
                }
                if named.iter().all(|(_, member)| member.is_none()) {
                    // Not modelled by the handler's struct (ignored, as ASP.NET
                    // ignores unknown keys), parsed leniently, or rejected
                    // before the query binds.
                    skipped += 1;
                    continue;
                }
                checked += 1;
                let first = named.iter().find_map(|(_, m)| m.clone());
                for (key, member) in &named {
                    assert_eq!(
                        member, &first,
                        "{method} {path}: `?{key}=zz` did not bind the member the other \
                         spellings bind (case-sensitive query binding?): {named:?}"
                    );
                }
            }
        }
    }
    println!("query casing: {checked} typed parameters checked, {skipped} not reached");
    misnamed.dedup();
    assert!(
        misnamed.is_empty(),
        "keyed other than the contract names the parameter: {misnamed:#?}"
    );
    assert!(
        checked >= MIN_PARAMS_CHECKED,
        "only {checked} query parameters were compared (floor {MIN_PARAMS_CHECKED})"
    );
}

/// A core route's query 400 is Jellyfin 12.4's `ValidationProblemDetails`
/// byte for byte but for the `traceId` (each case measured on the stock image,
/// 2026-12-18): every failing member, in model-state order (length, then
/// name), worded as ASP.NET words it ("not valid" for a value that does not
/// convert, quoting every non-empty value of the key; "invalid" for a blank
/// value type; "required" for an absent member or a blank required string),
/// with `System.Text.Json`'s escapes.
#[tokio::test]
async fn a_core_routes_query_400_is_jellyfins_problem_document() {
    const PREFIX: &str = concat!(
        r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.1","#,
        r#""title":"One or more validation errors occurred.","status":400,"errors":"#
    );
    let router = create_router(elevated_fake_state());
    for (method, uri, errors) in [
        (
            "GET",
            "/Search/Hints?limit=abc&startIndex=x&userId=y",
            r#"{"limit":["The value \u0027abc\u0027 is not valid."],"userId":["The value \u0027y\u0027 is not valid."],"searchTerm":["The searchTerm field is required."],"startIndex":["The value \u0027x\u0027 is not valid."]}"#,
        ),
        (
            "GET",
            "/Items?limit=abc&startIndex=xyz&enableTotalRecordCount=",
            r#"{"limit":["The value \u0027abc\u0027 is not valid."],"startIndex":["The value \u0027xyz\u0027 is not valid."],"enableTotalRecordCount":["The value \u0027\u0027 is invalid."]}"#,
        ),
        (
            "GET",
            "/Items?LIMIT=abc&limit=7&enableTotalRecordCount=%20&enableTotalRecordCount=x",
            r#"{"limit":["The value \u0027abc,7\u0027 is not valid."],"enableTotalRecordCount":["The value \u0027 ,x\u0027 is invalid."]}"#,
        ),
        (
            "GET",
            "/Items?limit=a%27b%3Cc%26d%22e%C3%A9",
            r#"{"limit":["The value \u0027a\u0027b\u003Cc\u0026d\u0022e\u00E9\u0027 is not valid."]}"#,
        ),
        (
            "GET",
            "/Search/Hints?searchTerm=%20",
            r#"{"searchTerm":["The searchTerm field is required."]}"#,
        ),
        (
            "DELETE",
            "/Library/VirtualFolders?name=%20",
            r#"{"name":["The name field is required."]}"#,
        ),
        (
            "POST",
            "/Items/{ITEM}/Images/Primary/0/Index?newIndex=%20",
            r#"{"newIndex":["The value \u0027 \u0027 is invalid."]}"#,
        ),
        (
            "POST",
            "/Items/{ITEM}/Images/Primary/0/Index",
            r#"{"newIndex":["The newIndex field is required."]}"#,
        ),
        (
            "POST",
            "/Items/{ITEM}/RemoteImages/Download?type=Nope",
            r#"{"type":["The value \u0027Nope\u0027 is not valid."]}"#,
        ),
        // `EnumTypeModelBinder`: a number no member has, or members that OR
        // to none (`Disc` 6 | `Menu` 9 = 15), is "invalid" (gl-2177).
        (
            "POST",
            "/Items/{ITEM}/RemoteImages/Download?type=99&TYPE=1",
            r#"{"type":["The value \u002799,1\u0027 is invalid."]}"#,
        ),
        (
            "POST",
            "/Items/{ITEM}/RemoteImages/Download?type=Disc,Menu",
            r#"{"type":["The value \u0027Disc,Menu\u0027 is invalid."]}"#,
        ),
        (
            "POST",
            "/Sessions/abc/Viewing?itemType=999",
            r#"{"itemId":["The itemId field is required."],"itemName":["The itemName field is required."],"itemType":["The value \u0027999\u0027 is invalid."]}"#,
        ),
    ] {
        let uri = uri.replace("{ITEM}", "00000000000000000000000000000001");
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .body(Body::empty())
            .expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method} {uri}");
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "application/json; charset=utf-8",
            "{method} {uri}"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body = String::from_utf8_lossy(&bytes);
        assert!(
            ferrofin_api::test_support::query_problem_errors(&body).is_object(),
            "{body}"
        );
        let (document, _) = body
            .rsplit_once(r#","traceId":"#)
            .unwrap_or_else(|| panic!("{method} {uri}: {body}"));
        assert_eq!(document, format!("{PREFIX}{errors}"), "{method} {uri}");
    }
}
