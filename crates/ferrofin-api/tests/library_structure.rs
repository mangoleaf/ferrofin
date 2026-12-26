//! Library structure — virtual folders, media paths, library options, physical/available.
//!
//! Drives every `LibraryStructureController` + the two `LibraryController`
//! structure-read routes through the real router, against the in-memory
//! [`FakeVirtualFolders`] double, asserting the ported status codes and payload
//! shapes:
//!
//! - `GET/POST/DELETE /Library/VirtualFolders`
//! - `POST /Library/VirtualFolders/Name`
//! - `POST /Library/VirtualFolders/LibraryOptions`
//! - `POST /Library/VirtualFolders/Paths`, `.../Paths/Update`, `DELETE .../Paths`
//! - `GET /Library/PhysicalPaths`
//! - `GET /Libraries/AvailableOptions`

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_api::AppState;
use ferrofin_api::create_router;
use ferrofin_api::test_support::{
    ApiKeyAuthService, AuthedAuthService, CountingScans, FakeAuthService, FakeVirtualFolders,
    authed_state_with_library_and_monitor, authed_state_with_virtual_folders,
    elevated_state_with_virtual_folders, fake_state, setup_complete_state,
};
use tower::ServiceExt;

/// The permissive-auth token the handlers accept (any non-empty token works with
/// the always-authenticating auth service).
const TOKEN: &str = "valid";

/// Reads a response body as JSON.
async fn json_body(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    if bytes.is_empty() {
        return serde_json::Value::Null;
    }
    serde_json::from_slice(&bytes).expect("json body")
}

/// Builds a working authed state and returns it plus the shared fake handle.
fn working_state() -> (AppState, Arc<FakeVirtualFolders>) {
    let vf = Arc::new(FakeVirtualFolders::working());
    (authed_state_with_virtual_folders(vf.clone()), vf)
}

#[tokio::test]
async fn get_virtual_folders_returns_the_list() {
    let (state, vf) = working_state();
    // Pre-seed one folder through the trait.
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &*vf,
        "Movies",
        Some(ferrofin_model::entities::CollectionTypeOptions::movies),
        &ferrofin_model::configuration::LibraryOptions::default(),
    )
    .await
    .unwrap();

    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri("/Library/VirtualFolders")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert!(json.is_array());
    assert_eq!(json[0]["Name"], "Movies");
    assert_eq!(json[0]["CollectionType"], "movies");
}

#[tokio::test]
async fn get_virtual_folders_accessible_during_first_time_setup() {
    // LibraryStructureController is `[Authorize(FirstTimeSetupOrElevated)]`: while
    // the startup wizard is incomplete (the fake config's default), the endpoint is
    // reachable WITHOUT a token so the setup wizard can list/add libraries.
    let state = fake_state().with_virtual_folders(Arc::new(FakeVirtualFolders::working()));
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri("/Library/VirtualFolders")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn add_virtual_folder_succeeds_with_query_and_body() {
    let (state, vf) = working_state();
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders?name=Shows&collectionType=tvshows")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"LibraryOptions":{"Enabled":true,"PathInfos":[]}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let folders = ferrofin_traits::library::VirtualFolderManager::get_virtual_folders(&*vf)
        .await
        .unwrap();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0].name.as_deref(), Some("Shows"));
    assert_eq!(
        folders[0].collection_type,
        Some(ferrofin_model::entities::CollectionTypeOptions::tvshows)
    );
}

#[tokio::test]
async fn add_virtual_folder_without_body_uses_query_paths() {
    let (state, vf) = working_state();
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders?name=Music&paths=/a,/b")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let folders = ferrofin_traits::library::VirtualFolderManager::get_virtual_folders(&*vf)
        .await
        .unwrap();
    assert_eq!(folders[0].locations, vec!["/a".to_owned(), "/b".to_owned()]);
}

/// `paths` binds through `CommaDelimitedCollectionModelBinder`: it drops the
/// empty pieces, then trims each one, so a whitespace-only piece reaches the
/// manager as `""`.
#[tokio::test]
async fn add_virtual_folder_keeps_a_blank_query_path_as_the_binder_does() {
    let (state, vf) = working_state();
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders?name=Music&paths=/a,,%20/b,%20")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let folders = ferrofin_traits::library::VirtualFolderManager::get_virtual_folders(&*vf)
        .await
        .unwrap();
    assert_eq!(
        folders[0].locations,
        vec!["/a".to_owned(), "/b".to_owned(), String::new()]
    );
}

#[tokio::test]
async fn add_virtual_folder_rejects_names_outside_the_upstream_regex() {
    let (state, vf) = working_state();
    let router = create_router(state);
    for name in [
        "",
        "%20%20",
        "%20Leading",
        "Trailing%20",
        "Line%0ABreak",
        "%C2%A0Name",
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/Library/VirtualFolders?name={name}"))
                    .header("X-Emby-Token", TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
    }
    let virtual_folders = ferrofin_traits::library::VirtualFolderManager::get_virtual_folders(&*vf)
        .await
        .unwrap();
    assert!(virtual_folders.is_empty(), "{virtual_folders:?}");
}

#[tokio::test]
async fn remove_virtual_folder_deletes_and_missing_is_404() {
    let (state, vf) = working_state();
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &*vf,
        "Lib",
        None,
        &ferrofin_model::configuration::LibraryOptions::default(),
    )
    .await
    .unwrap();
    let router = create_router(state);

    let ok = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/Library/VirtualFolders?name=Lib")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::NO_CONTENT);

    let missing = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/Library/VirtualFolders?name=Ghost")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn rename_virtual_folder_conflict_is_409_and_missing_is_404() {
    let (state, vf) = working_state();
    for name in ["A", "B"] {
        ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
            &*vf,
            name,
            None,
            &ferrofin_model::configuration::LibraryOptions::default(),
        )
        .await
        .unwrap();
    }
    let router = create_router(state);

    // Rename A -> B (B exists) → 409.
    let conflict = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Name?name=A&newName=B")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);

    // Rename missing source → 404.
    let missing = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Name?name=Ghost&newName=Z")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // Empty newName → 400.
    let bad = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Name?name=A&newName=%20")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn add_media_path_variants_and_validation() {
    let (state, vf) = working_state();
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &*vf,
        "Lib",
        None,
        &ferrofin_model::configuration::LibraryOptions::default(),
    )
    .await
    .unwrap();
    let router = create_router(state);

    // Bare Path form.
    let ok = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Paths")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"Name":"Lib","Path":"/media/x"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::NO_CONTENT);

    // Neither Path nor PathInfo → 400.
    let bad = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Paths")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"Name":"Lib"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // Empty name → 400.
    let empty = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Paths")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"Name":"","Path":"/x"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn update_media_path_requires_name_and_path_info() {
    let (state, vf) = working_state();
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &*vf,
        "Lib",
        None,
        &ferrofin_model::configuration::LibraryOptions::default(),
    )
    .await
    .unwrap();
    let router = create_router(state);

    let ok = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Paths/Update")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"Name":"Lib","PathInfo":{"Path":"/x"}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::NO_CONTENT);

    // Missing name → 400.
    let bad = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Paths/Update")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"PathInfo":{"Path":"/x"}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

/// `"PathInfo": {}` binds as upstream's `MediaPathInfo()` does, with `Path` set to
/// `""`, and `UpdateMediaPath` only null-checks the `PathInfo`, so the request is a
/// 204 (gl-1206).
#[tokio::test]
async fn update_media_path_binds_an_empty_path_info() {
    let (state, vf) = working_state();
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &*vf,
        "Lib",
        None,
        &ferrofin_model::configuration::LibraryOptions::default(),
    )
    .await
    .unwrap();
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/Paths/Update")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"Name":"Lib","PathInfo":{}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn remove_media_path_validates_and_removes() {
    let (state, vf) = working_state();
    let mut options = ferrofin_model::configuration::LibraryOptions::default();
    options
        .path_infos
        .push(ferrofin_model::configuration::MediaPathInfo {
            path: "/x".to_owned(),
        });
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(&*vf, "Lib", None, &options)
        .await
        .unwrap();
    let router = create_router(state);

    let ok = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/Library/VirtualFolders/Paths?name=Lib&path=/x")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::NO_CONTENT);

    // Empty path → 400.
    let bad = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/Library/VirtualFolders/Paths?name=Lib&path=")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn update_library_options_by_name_and_missing_is_404() {
    let (state, vf) = working_state();
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &*vf,
        "Lib",
        None,
        &ferrofin_model::configuration::LibraryOptions::default(),
    )
    .await
    .unwrap();
    let router = create_router(state);

    let ok = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/LibraryOptions")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"Id":"00000000-0000-0000-0000-000000000000","Name":"Lib","LibraryOptions":{"Enabled":false,"PathInfos":[]}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::NO_CONTENT);

    // Only an id, and it matches no library → 404.
    let missing = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/LibraryOptions")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"Id":"00000000-0000-0000-0000-000000000001","LibraryOptions":{"Enabled":false,"PathInfos":[]}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

/// `POST /Library/VirtualFolders/LibraryOptions` with `body`, returning the status
/// and the JSON body.
async fn post_options_body(router: &axum::Router, body: String) -> (StatusCode, serde_json::Value) {
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/LibraryOptions")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    (status, json_body(res).await)
}

/// A body without `LibraryOptions`, or with `"LibraryOptions": null`, is refused
/// and writes nothing (gl-1204). Upstream dereferences `request.LibraryOptions!`
/// after the library lookup and before any write, so the request fails with the
/// library's options untouched; saving the defaults instead would wipe every
/// setting and the recorded `PathInfos`. An unknown library is still a 404 first,
/// as upstream's lookup comes before the dereference.
#[tokio::test]
async fn update_library_options_without_options_is_400_and_writes_nothing() {
    let (state, vf) = working_state();
    let options = ferrofin_model::configuration::LibraryOptions {
        enable_trickplay_image_extraction: true,
        enable_realtime_monitor: false,
        path_infos: vec![ferrofin_model::configuration::MediaPathInfo {
            path: "/media/lib".to_owned(),
        }],
        ..Default::default()
    };
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(&*vf, "Lib", None, &options)
        .await
        .unwrap();
    let router = create_router(state);
    let before = folders(&router).await;
    let id = before[0]["ItemId"].as_str().unwrap().to_owned();

    for body in [
        format!(r#"{{"Id":"{id}"}}"#),
        format!(r#"{{"Id":"{id}","LibraryOptions":null}}"#),
        r#"{"Name":"Lib"}"#.to_owned(),
    ] {
        let (status, error) = post_options_body(&router, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            error,
            serde_json::json!({"error": "bad request: LibraryOptions must not be null"}),
            "{body}"
        );
        assert_eq!(
            folders(&router).await,
            before,
            "a refused request must leave the library as it was: {body}"
        );
    }

    // The lookup comes first: an unknown library without options is a 404.
    let (status, _) = post_options_body(
        &router,
        r#"{"Id":"00000000-0000-0000-0000-000000000001"}"#.to_owned(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Without a `Name`, a missing, null or all-zero `Id` is a 400 that writes nothing:
/// upstream binds a missing `Id` as `Guid.Empty`, which `GetItemById` refuses with
/// `ArgumentException("Guid can't be empty")`, and a null one fails to bind
/// (gl-1206).
#[tokio::test]
async fn update_library_options_without_an_id_is_400_and_writes_nothing() {
    let (state, vf) = working_state();
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &*vf,
        "Lib",
        None,
        &ferrofin_model::configuration::LibraryOptions::default(),
    )
    .await
    .unwrap();
    let router = create_router(state);
    let before = folders(&router).await;
    for body in [
        r#"{"LibraryOptions":{"Enabled":false,"PathInfos":[]}}"#,
        r#"{"Id":null,"LibraryOptions":{"Enabled":false,"PathInfos":[]}}"#,
        r#"{"Id":"00000000-0000-0000-0000-000000000000","LibraryOptions":{"Enabled":false,"PathInfos":[]}}"#,
        "{}",
    ] {
        let (status, error) = post_options_body(&router, body.to_owned()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            error,
            serde_json::json!({"error": "bad request: Guid can't be empty"}),
            "{body}"
        );
        assert_eq!(folders(&router).await, before, "{body}");
    }
}

/// `GET /Library/VirtualFolders` as JSON, for tests that key off the projected `ItemId`.
async fn folders(router: &axum::Router) -> serde_json::Value {
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/Library/VirtualFolders")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// `POST /Library/VirtualFolders/LibraryOptions` keyed by `id` alone — no `Name`, which
/// is what jellyfin-web sends.
async fn post_options(router: &axum::Router, id: &str, trickplay: bool) -> StatusCode {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/LibraryOptions")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"Id":"{id}","LibraryOptions":{{"EnableTrickplayImageExtraction":{trickplay},"PathInfos":[]}}}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

/// The id-only form is the *only* one a real client can use — `UpdateLibraryOptionsDto`
/// carries `Guid Id` and nothing else — and the id it echoes back is the dashless
/// `ItemId` from `GET /Library/VirtualFolders`. C# resolves it with
/// `GetItemById<CollectionFolder>(request.Id)`, a `Guid` lookup that does not care how
/// the id was spelled, so both spellings must resolve and the option must round-trip.
#[tokio::test]
async fn update_library_options_by_projected_item_id_round_trips() {
    let (state, vf) = working_state();
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &*vf,
        "Lib",
        None,
        &ferrofin_model::configuration::LibraryOptions::default(),
    )
    .await
    .unwrap();
    let router = create_router(state);

    // The id exactly as the server projects it: dashless, no `Name` in the body.
    let listed = folders(&router).await;
    let projected = listed[0]["ItemId"].as_str().unwrap().to_owned();
    assert!(
        !projected.contains('-'),
        "ItemId must be projected dashless like Guid.ToString(\"N\"), got {projected}"
    );
    assert_eq!(
        post_options(&router, &projected, true).await,
        StatusCode::NO_CONTENT
    );
    let after = folders(&router).await;
    assert_eq!(
        after[0]["LibraryOptions"]["EnableTrickplayImageExtraction"],
        serde_json::json!(true),
        "the write must be reflected in the read-back"
    );

    // The same id hyphenated must resolve too — C#'s `Guid` lookup is format-agnostic.
    let hyphenated = uuid::Uuid::parse_str(&projected).unwrap().to_string();
    assert!(hyphenated.contains('-'));
    assert_eq!(
        post_options(&router, &hyphenated, false).await,
        StatusCode::NO_CONTENT
    );
    let after = folders(&router).await;
    assert_eq!(
        after[0]["LibraryOptions"]["EnableTrickplayImageExtraction"],
        serde_json::json!(false)
    );
}

/// Two libraries must project **distinct** `ItemId`s, and an id-keyed write must
/// land on exactly the one it addressed.
///
/// The real manager derives the id from the library's path, so distinct libraries
/// always differ; the fake's projection has to preserve that or a two-library test
/// would silently key both rows to the same id and the "wrote the right one"
/// assertion above would hold vacuously.
#[tokio::test]
async fn distinct_libraries_project_distinct_ids_and_writes_do_not_cross() {
    let (state, vf) = working_state();
    for name in ["Movies", "Shows"] {
        ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
            &*vf,
            name,
            None,
            &ferrofin_model::configuration::LibraryOptions::default(),
        )
        .await
        .unwrap();
    }
    let router = create_router(state);

    let listed = folders(&router).await;
    let ids: Vec<String> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["ItemId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(
        ids[0], ids[1],
        "distinct libraries must not share an ItemId"
    );

    // The projection must separate names the *old* tiling fold mapped together:
    // it filled the 16 id bytes with `name[i % len] + i`, so any name and its own
    // repetition produced the identical id.
    assert_ne!(
        ferrofin_api::test_support::FakeVirtualFolders::projected_item_id("ab"),
        ferrofin_api::test_support::FakeVirtualFolders::projected_item_id("abab"),
        "a name and its repetition must not fold to the same ItemId"
    );

    assert_eq!(
        post_options(&router, &ids[0], true).await,
        StatusCode::NO_CONTENT
    );
    let after = folders(&router).await;
    assert_eq!(
        after[0]["LibraryOptions"]["EnableTrickplayImageExtraction"],
        serde_json::json!(true)
    );
    assert_eq!(
        after[1]["LibraryOptions"]["EnableTrickplayImageExtraction"],
        serde_json::json!(false),
        "the write must not leak onto the other library"
    );
}

#[tokio::test]
async fn physical_paths_unions_locations() {
    // `GET /Library/PhysicalPaths` is `RequiresElevation` upstream.
    let vf = Arc::new(FakeVirtualFolders::working());
    let state = elevated_state_with_virtual_folders(vf.clone());
    let mut options = ferrofin_model::configuration::LibraryOptions::default();
    options
        .path_infos
        .push(ferrofin_model::configuration::MediaPathInfo {
            path: "/media/a".to_owned(),
        });
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(&*vf, "Lib", None, &options)
        .await
        .unwrap();

    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri("/Library/PhysicalPaths")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json, serde_json::json!(["/media/a"]));
}

#[tokio::test]
async fn available_options_delegates_to_provider_manager() {
    // The handler resolves the representative item types and delegates the whole
    // projection to the provider manager (the real registry is tested in
    // `ferrofin-providers::library_options`). With the default fake provider this
    // is an empty-but-valid `LibraryOptionsResultDto`.
    let (state, _vf) = working_state();
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri("/Libraries/AvailableOptions?libraryContentType=movies")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert!(json["MetadataSavers"].is_array());
    assert!(json["TypeOptions"].is_array());
}

#[tokio::test]
async fn available_options_without_content_type_is_ok() {
    let (state, _vf) = working_state();
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri("/Libraries/AvailableOptions")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// The registered media segment providers are listed for a library whose
/// representative types include a `Video` or an `Audio`, and for no other:
/// `MediaSegmentManager.GetSupportedProviders` answers none for a box set, and
/// `GetAllMetadataPlugins` has no `Playlist` summary.
#[tokio::test]
async fn available_options_lists_segment_providers_for_video_and_audio_libraries_only() {
    let (state, _vf) = working_state();
    let router = create_router(state);
    let fake = serde_json::json!([{"Name": "Fake Segments", "DefaultEnabled": true}]);
    for (content_type, expected) in [
        ("?libraryContentType=movies", &fake),
        ("?libraryContentType=tvshows", &fake),
        ("?libraryContentType=music", &fake),
        ("?libraryContentType=musicvideos", &fake),
        ("?libraryContentType=homevideos", &fake),
        ("?libraryContentType=photos", &fake),
        // Audiobooks.
        ("?libraryContentType=books", &fake),
        ("", &fake),
        ("?libraryContentType=boxsets", &serde_json::json!([])),
        ("?libraryContentType=playlists", &serde_json::json!([])),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/Libraries/AvailableOptions{content_type}"))
                    .header("X-Emby-Token", TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{content_type}");
        let json = json_body(response).await;
        assert_eq!(&json["MediaSegmentProviders"], expected, "{content_type}");
    }
}

#[tokio::test]
async fn backend_failure_maps_to_500() {
    let state = authed_state_with_virtual_folders(Arc::new(FakeVirtualFolders::failing()));
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri("/Library/VirtualFolders")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

/// The complete Jellyfin Web library editor payload (`library` in
/// `fixtures/dashboard-settings.json`, whose provenance `tests/config.rs`
/// records), through creation and ID-based update.
#[tokio::test]
async fn current_web_library_options_survive_creation_and_update() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/dashboard-settings.json")).unwrap();
    let mut options = fixture["library"].clone();
    let (state, _vf) = working_state();
    let router = create_router(state);
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders?name=Fixture&collectionType=movies")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({"LibraryOptions": options}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let listed = folders(&router).await;
    for (field, expected) in options.as_object().unwrap() {
        // Web still sends this hardcoded false. Jellyfin v12 removed it from
        // LibraryOptions; it is not an editable control or a stored setting.
        if field == "EnableArchiveMediaFiles" {
            continue;
        }
        assert_eq!(
            &listed[0]["LibraryOptions"][field], expected,
            "created library: {field}"
        );
    }
    options["Enabled"] = serde_json::json!(false);
    options["TypeOptions"][0]["SimilarItemProviders"] =
        serde_json::json!(["Local Genre/Tag", "TheMovieDb"]);
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Library/VirtualFolders/LibraryOptions")
                .header("X-Emby-Token", TOKEN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({"Id": listed[0]["ItemId"], "LibraryOptions": options})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let updated = folders(&router).await;
    for (field, expected) in options.as_object().unwrap() {
        // Web still sends this hardcoded false. Jellyfin v12 removed it from
        // LibraryOptions; it is not an editable control or a stored setting.
        if field == "EnableArchiveMediaFiles" {
            continue;
        }
        assert_eq!(
            &updated[0]["LibraryOptions"][field], expected,
            "updated library: {field}"
        );
    }
}

/// FakeLibrary panics if a scan is queued: a default/false rename must neither
/// index newly added files nor replace metadata through a background refresh.
#[tokio::test]
async fn rename_without_refresh_does_not_queue_a_scan() {
    for refresh in ["", "&refreshLibrary=false"] {
        let (state, vf) = working_state();
        ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
            &*vf,
            "Old",
            None,
            &ferrofin_model::configuration::LibraryOptions::default(),
        )
        .await
        .unwrap();
        let response = create_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/Library/VirtualFolders/Name?name=Old&newName=New{refresh}"
                    ))
                    .header("X-Emby-Token", TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let folders = ferrofin_traits::library::VirtualFolderManager::get_virtual_folders(&*vf)
            .await
            .unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name.as_deref(), Some("New"));
    }
}

#[tokio::test]
async fn structure_routes_require_an_administrator_once_setup_is_complete() {
    // Upstream gates the whole controller `FirstTimeSetupOrElevated`
    // (LibraryStructureController.cs:31): anonymous only while the wizard runs,
    // an administrator afterwards. An ordinary account must never reach a
    // handler that deletes, renames or retargets a library.
    let routes = [
        ("GET", "/Library/VirtualFolders", ""),
        ("POST", "/Library/VirtualFolders?name=Shows", ""),
        ("DELETE", "/Library/VirtualFolders?name=Movies", ""),
        (
            "POST",
            "/Library/VirtualFolders/Name?name=Movies&newName=Films",
            "",
        ),
        (
            "POST",
            "/Library/VirtualFolders/LibraryOptions",
            r#"{"Name":"Movies","LibraryOptions":{}}"#,
        ),
        (
            "POST",
            "/Library/VirtualFolders/Paths",
            r#"{"Name":"Movies","PathInfo":{"Path":"/m"}}"#,
        ),
        (
            "POST",
            "/Library/VirtualFolders/Paths/Update",
            r#"{"Name":"Movies","PathInfo":{"Path":"/m"}}"#,
        ),
        (
            "DELETE",
            "/Library/VirtualFolders/Paths?name=Movies&path=/m",
            "",
        ),
    ];
    for (method, uri, body) in routes {
        let state = setup_complete_state(Arc::new(AuthedAuthService))
            .with_virtual_folders(Arc::new(FakeVirtualFolders::working()));
        let response = create_router(state)
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("X-Emby-Token", TOKEN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }

    // Anonymous is only for the wizard: after setup it is `401`.
    let state = setup_complete_state(Arc::new(FakeAuthService))
        .with_virtual_folders(Arc::new(FakeVirtualFolders::working()));
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri("/Library/VirtualFolders")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // An administrator still gets through (an API key is elevated upstream).
    let state = setup_complete_state(Arc::new(ApiKeyAuthService))
        .with_virtual_folders(Arc::new(FakeVirtualFolders::working()));
    let response = create_router(state)
        .oneshot(
            Request::builder()
                .uri("/Library/VirtualFolders")
                .header("X-Emby-Token", TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// A [`LibraryMonitor`](ferrofin_traits::library::LibraryMonitor) that counts
/// its restarts.
#[derive(Default)]
struct CountingMonitor(AtomicUsize);

#[async_trait::async_trait]
impl ferrofin_traits::library::LibraryMonitor for CountingMonitor {
    async fn start(&self) -> Result<(), ferrofin_traits::error::ServiceError> {
        Ok(())
    }
    async fn stop(&self) -> Result<(), ferrofin_traits::error::ServiceError> {
        Ok(())
    }
    fn restart(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    async fn report_file_system_changed(
        &self,
        _path: &str,
    ) -> Result<(), ferrofin_traits::error::ServiceError> {
        Ok(())
    }
}

/// Sends `method uri` (with an optional JSON `body`) to a router whose
/// virtual folders are `vf`, and returns `(status, monitor restarts, queued
/// scans)`.
async fn structure_request(
    vf: FakeVirtualFolders,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, usize, usize) {
    let scans = Arc::new(CountingScans::default());
    let monitor = Arc::new(CountingMonitor::default());
    let state = authed_state_with_library_and_monitor(scans.clone(), monitor.clone())
        .with_virtual_folders(Arc::new(vf));
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Emby-Token", TOKEN);
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let status = create_router(state)
        .oneshot(
            request
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
                .unwrap(),
        )
        .await
        .unwrap()
        .status();
    (
        status,
        monitor.0.load(Ordering::SeqCst),
        scans.0.load(Ordering::SeqCst),
    )
}

/// Upstream makes each structure change in a `try` and restarts the monitor
/// or queues the requested refresh in `finally`, after its argument,
/// existence and conflict checks: a change that fails part-way still gets
/// both, and the request still fails.
#[rstest::rstest]
#[case::add_library(
    "POST",
    "/Library/VirtualFolders?name=Movies&refreshLibrary=true",
    None
)]
#[case::remove_library(
    "DELETE",
    "/Library/VirtualFolders?name=Movies&refreshLibrary=true",
    None
)]
#[case::rename_library(
    "POST",
    "/Library/VirtualFolders/Name?name=Movies&newName=Films&refreshLibrary=true",
    None
)]
#[case::add_media_path(
    "POST",
    "/Library/VirtualFolders/Paths?refreshLibrary=true",
    Some(r#"{"Name":"Movies","Path":"/media/movies"}"#)
)]
#[case::remove_media_path(
    "DELETE",
    "/Library/VirtualFolders/Paths?name=Movies&path=/media/movies&refreshLibrary=true",
    None
)]
#[tokio::test]
async fn a_structure_change_that_fails_part_way_still_restarts_and_refreshes(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: Option<&str>,
) {
    // Every manager step fails with a backend error, as one after the change.
    let (status, restarts, scans) =
        structure_request(FakeVirtualFolders::failing(), method, uri, body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(restarts, 1, "monitor restarted");
    assert_eq!(scans, 1, "requested scan queued");
}

/// A change refused by upstream's checks before its `try` (a missing
/// library, 404; a taken name, 409; a bad argument, 400) changes nothing,
/// so nothing is restarted or scanned.
#[rstest::rstest]
#[case::missing_library(
    "DELETE",
    "/Library/VirtualFolders?name=Gone&refreshLibrary=true",
    StatusCode::NOT_FOUND
)]
#[case::taken_name(
    "POST",
    "/Library/VirtualFolders/Name?name=Movies&newName=Films&refreshLibrary=true",
    StatusCode::CONFLICT
)]
#[case::bad_name(
    "POST",
    "/Library/VirtualFolders?name=%20Movies&refreshLibrary=true",
    StatusCode::BAD_REQUEST
)]
#[tokio::test]
async fn a_structure_change_refused_up_front_neither_restarts_nor_refreshes(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] expected: StatusCode,
) {
    let vf = FakeVirtualFolders::working();
    for name in ["Movies", "Films"] {
        ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
            &vf,
            name,
            None,
            &ferrofin_model::configuration::LibraryOptions::default(),
        )
        .await
        .unwrap();
    }
    let (status, restarts, scans) = structure_request(vf, method, uri, None).await;
    assert_eq!(status, expected);
    assert_eq!((restarts, scans), (0, 0));
}

/// A [`LibraryMonitor`](ferrofin_traits::library::LibraryMonitor) whose watch
/// walk never ends: `start` is a recursive watch of a library on a mount that
/// stopped answering. It counts the restarts it is asked for.
#[derive(Default)]
struct StuckWalkMonitor {
    restarts: AtomicUsize,
}

#[async_trait::async_trait]
impl ferrofin_traits::library::LibraryMonitor for StuckWalkMonitor {
    async fn start(&self) -> Result<(), ferrofin_traits::error::ServiceError> {
        std::future::pending().await
    }
    async fn stop(&self) -> Result<(), ferrofin_traits::error::ServiceError> {
        Ok(())
    }
    /// A real monitor's restart runs this walk on its own task.
    fn restart(&self) {
        self.restarts.fetch_add(1, Ordering::SeqCst);
    }
    async fn report_file_system_changed(
        &self,
        _path: &str,
    ) -> Result<(), ferrofin_traits::error::ServiceError> {
        Ok(())
    }
}

/// Upstream's `LibraryMonitor.Start` creates each watcher on a thread-pool
/// task (`StartWatchingPath`'s `Task.Run`), and the path and rename actions
/// call it from a `Task.Run` of their own, so no structure request waits for a
/// watch to exist. Every structure change answers while the monitor's walk is
/// still running, and asks for exactly one restart, but `Paths/Update`, which
/// changes no location and, as upstream's, restarts nothing.
#[rstest::rstest]
#[case::add_library("POST", "/Library/VirtualFolders?name=Films", None, 1)]
#[case::remove_library("DELETE", "/Library/VirtualFolders?name=Movies", None, 1)]
#[case::rename_library(
    "POST",
    "/Library/VirtualFolders/Name?name=Movies&newName=Films",
    None,
    1
)]
#[case::add_media_path(
    "POST",
    "/Library/VirtualFolders/Paths",
    Some(r#"{"Name":"Movies","Path":"/media/films"}"#),
    1
)]
#[case::update_media_path(
    "POST",
    "/Library/VirtualFolders/Paths/Update",
    Some(r#"{"Name":"Movies","PathInfo":{"Path":"/media/movies"}}"#),
    0
)]
#[case::remove_media_path(
    "DELETE",
    "/Library/VirtualFolders/Paths?name=Movies&path=/media/movies",
    None,
    1
)]
#[case::library_options(
    "POST",
    "/Library/VirtualFolders/LibraryOptions",
    Some(r#"{"Name":"Movies","LibraryOptions":{"EnableRealtimeMonitor":true}}"#),
    1
)]
#[tokio::test(start_paused = true)]
async fn a_structure_change_answers_before_the_monitor_has_watched_anything(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: Option<&str>,
    #[case] restarts: usize,
) {
    let vf = FakeVirtualFolders::working();
    ferrofin_traits::library::VirtualFolderManager::add_virtual_folder(
        &vf,
        "Movies",
        None,
        &ferrofin_model::configuration::LibraryOptions {
            path_infos: vec![ferrofin_model::configuration::MediaPathInfo {
                path: "/media/movies".to_owned(),
            }],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let monitor = Arc::new(StuckWalkMonitor::default());
    let state =
        authed_state_with_library_and_monitor(Arc::new(CountingScans::default()), monitor.clone())
            .with_virtual_folders(Arc::new(vf));
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Emby-Token", TOKEN);
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let request = request
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
        .unwrap();
    // Paused time: the deadline lapses as soon as the request has nothing
    // left to do but wait, so its length only has to be non-zero.
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        create_router(state).oneshot(request),
    )
    .await
    .expect("the structure request waited for the monitor's watch walk")
    .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        monitor.restarts.load(Ordering::SeqCst),
        restarts,
        "restarts asked"
    );
}
