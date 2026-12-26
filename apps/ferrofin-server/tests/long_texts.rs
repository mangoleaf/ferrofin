//! A client that sends a text too long for PostgreSQL's indexes is told so, and nothing of
//! its request is stored; SQLite stores the text.

use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql::Backend;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::{file_db, incompressible};
use ferrofin_server::{config::Config, state::build_app_state};
use ferrofin_traits::persistence::ItemPersistenceService as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

/// Sends one JSON request from the device `device`; returns the status and the answer.
async fn call(
    router: &axum::Router,
    (device, token): (&str, &str),
    (method, uri): (&str, &str),
    body: &Value,
) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(
            header::AUTHORIZATION,
            format!(
                r#"MediaBrowser Client="t", Device="t", DeviceId="{device}", Version="1", Token="{token}""#
            ),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("a request");
    let response = router.clone().oneshot(request).await.expect("an answer");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Writes what this thread logs to `file`, as long as the guard lives.
fn log_to(file: &Path) -> tracing::subscriber::DefaultGuard {
    let file = std::fs::File::create(file).expect("a log");
    let log = tracing_subscriber::fmt()
        .with_writer(std::sync::Arc::new(file))
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false);
    tracing::subscriber::set_default(log.finish())
}

/// One line of `log` has the refused request and the index, which PostgreSQL names for a
/// text up to about 8,000 bytes.
fn assert_index_logged(log: &Path) {
    let parts = [
        "http.request.method=POST",
        "url.path=/Devices/Options",
        "request refused",
        "IX_DeviceOptions_",
    ];
    let log = std::fs::read_to_string(log).expect("the log");
    let mut lines = log.lines();
    assert!(
        lines.any(|line| parts.iter().all(|part| line.contains(part))),
        "{log}"
    );
}

#[tokio::test]
async fn a_client_is_told_that_a_text_is_too_long() {
    let temp = tempfile::tempdir().expect("a directory");
    let config = Config {
        admin_user: "admin".to_owned(),
        admin_password: "long-pw".to_owned(),
        ..Config::test_stub(temp.path())
    };
    for folder in ["config", "data", "cache"] {
        std::fs::create_dir_all(temp.path().join(folder)).expect("a directory");
    }
    let db = file_db(&config.database_path()).await;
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
        .expect("a wired server");
    ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
        .await
        .expect("an administrator");
    let router = ferrofin_api::create_router(wired.state.clone());
    let log_file = temp.path().join("requests.log");
    let _logging = log_to(&log_file);
    let any_length = db.backend() == Backend::Sqlite;

    let credentials = json!({ "Username": "admin", "Pw": "long-pw" });
    let sign_in = ("POST", "/Users/AuthenticateByName");
    let (status, body) = call(&router, ("tv", ""), sign_in, &credentials).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session: Value = serde_json::from_str(&body).expect("a session");
    let admin = ("tv", session["AccessToken"].as_str().expect("a token"));

    for length in [5_000, 20_000] {
        let uri = format!("/Devices/Options?id={}", incompressible(length));
        let name = json!({ "CustomName": "TV" });
        let (status, body) = call(&router, admin, ("POST", &uri), &name).await;
        if any_length {
            assert_eq!(status, StatusCode::NO_CONTENT, "{length}: {body}");
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{length}: {body}");
            // No index and nothing else of the database's error.
            assert_eq!(body, r#""a text is too long for the database to store""#);
            assert_index_logged(&log_file);
        }
    }

    let id = Uuid::from_u128(0x2289);
    ferrofin_core::FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[BaseItemEntity {
            id: guid_to_db(id),
            type_: "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
            name: Some("Film".to_owned()),
            sort_name: Some("film".to_owned()),
            ..BaseItemEntity::default()
        }])
        .await
        .expect("a film");
    let uri = format!("/Items/{id}");
    let long = incompressible(5_000);
    // Everything else of the edit fits; the cast is the first of its writes.
    let edit = |name: &str, tag: &str, actor: &str, imdb: &str| {
        json!({
            "Id": id, "Name": name, "Genres": ["Drama"], "Tags": [tag],
            "People": [{ "Name": "Ann", "Type": "Actor" }, { "Name": actor, "Type": "Actor" }],
            "ProviderIds": { "Imdb": imdb },
        })
    };
    let stored = || async {
        let user = session["User"]["Id"].as_str().expect("a user");
        let uri = format!("/Items/{id}?userId={user}");
        let (status, body) = call(&router, admin, ("GET", &uri), &Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let item: Value = serde_json::from_str(&body).expect("an item");
        let count = |field: &str| item[field].as_array().map_or(0, Vec::len);
        (count("Genres"), count("People"))
    };
    for (body, fields) in [
        (edit(&long, "calm", "Bob", "tt1"), "Name"),
        (edit("Film", &long, "Bob", "tt1"), "Tags"),
        (edit("Film", "calm", &long, "tt1"), "People"),
        (edit("Film", "calm", "Bob", &long), "ProviderIds"),
        (
            edit(&long, &long, &long, &long),
            "Name, Tags, People, ProviderIds",
        ),
    ] {
        let (status, answer) = call(&router, admin, ("POST", &uri), &body).await;
        if any_length {
            assert_eq!(status, StatusCode::NO_CONTENT, "{fields}: {answer}");
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{fields}: {answer}");
            let refusal = format!(r#""too long for the database to store: {fields}""#);
            assert_eq!(answer, refusal);
            assert_eq!(stored().await, (0, 0), "{fields}: nothing is stored");
        }
    }
    let fits = edit("Film", "calm", "Bob", "tt1");
    let (status, answer) = call(&router, admin, ("POST", &uri), &fits).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    assert_eq!(stored().await, (1, 2));
}
