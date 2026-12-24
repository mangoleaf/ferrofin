//! Browsing a folder with about as many children as SQLite binds in one
//! statement (32,766), over the real router and database (gl-2142).
use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_server::{config::Config, state::build_app_state};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const FOLDER: &str = "21420000-0000-4000-8000-000000000000";

async fn call(router: &axum::Router, token: &str, path: &str, body: Option<Value>) -> Value {
    let request = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(path)
        .header(
            header::AUTHORIZATION,
            format!(
                r#"MediaBrowser Client="large-folder-test", Device="fixture", DeviceId="large-folder-test", Version="1", Token="{token}""#
            ),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{path}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

/// Inserts the photos `from..=to` into [`FOLDER`] in one statement, stored
/// backwards so the listing has to sort them.
async fn add_photos(db: &Database, from: i64, to: i64) {
    sql::query(
        r#"WITH RECURSIVE n(i) AS (SELECT ?2 UNION ALL SELECT i - 1 FROM n WHERE i > ?1)
           INSERT INTO "BaseItems"
           ("Id", "Type", "Name", "SortName", "CleanName", "MediaType", "ParentId", "TopParentId",
            "PresentationUniqueKey", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
            "IsRepeat", "IsSeries", "IsVirtualItem")
           SELECT printf('%08X-2142-4000-8000-000000000001', i),
                  'MediaBrowser.Controller.Entities.Photo', printf('Photo %05d', i),
                  printf('photo %05d', i), printf('photo %05d', i), 'Photo', ?3, ?3,
                  printf('photo-%d', i), 0, 0, 0, 0, 0, 0, 0 FROM n"#,
    )
    .bind(from)
    .bind(to)
    .bind(FOLDER)
    .execute(db.writer())
    .await
    .unwrap();
}

fn names(page: &Value) -> Vec<&str> {
    page["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_folder_of_more_children_than_sqlite_binds_is_browsed() {
    let temp = tempfile::tempdir().unwrap();
    let config = Config {
        admin_user: "admin".to_owned(),
        admin_password: "large-folder-pw".to_owned(),
        ..Config::test_stub(temp.path())
    };
    std::fs::create_dir_all(&config.data_dir).unwrap();
    std::fs::create_dir_all(temp.path().join("config")).unwrap();
    let db = Database::connect(&config.database_url()).await.unwrap();
    db.run_migrations().await.unwrap();
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: "ffmpeg".into(),
        ffprobe: "ffprobe".into(),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown_tx)
        .await
        .unwrap();
    ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
        .await
        .unwrap();
    let router = ferrofin_api::create_router(wired.state.clone());
    let auth = call(
        &router,
        "",
        "/Users/AuthenticateByName",
        Some(json!({"Username": "admin", "Pw": "large-folder-pw"})),
    )
    .await;
    let token = auth["AccessToken"].as_str().unwrap();
    let user = auth["User"]["Id"].as_str().unwrap();
    let browse = format!("/Items?userId={user}&parentId={FOLDER}&sortOrder=Ascending");

    sql::query(
        r#"INSERT INTO "BaseItems" ("Id", "Type", "Name", "SortName", "IsFolder", "IsInMixedFolder",
            "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
           VALUES (?1, 'MediaBrowser.Controller.Entities.Folder', 'Dump', 'dump', 1, 0, 0, 0, 0, 0, 0)"#,
    )
    .bind(FOLDER)
    .execute(db.writer())
    .await
    .unwrap();

    // One short of the limit: the ids alone fit, but not with the binds the
    // sort adds after them.
    add_photos(&db, 1, 32_765).await;
    let page = call(
        &router,
        token,
        &format!("{browse}&sortBy=DatePlayed,SortName&startIndex=32763&limit=100"),
        None,
    )
    .await;
    assert_eq!(page["TotalRecordCount"], 32_765);
    assert_eq!(names(&page), ["Photo 32764", "Photo 32765"]);

    // Past the limit, as jellyfin-web lists a folder.
    add_photos(&db, 32_766, 33_000).await;
    let page = call(
        &router,
        token,
        &format!("{browse}&sortBy=IsFolder,SortName&startIndex=32998&limit=100"),
        None,
    )
    .await;
    assert_eq!(page["TotalRecordCount"], 33_000);
    assert_eq!(names(&page), ["Photo 32999", "Photo 33000"]);
    for task in wired.background {
        task.abort();
    }
}
