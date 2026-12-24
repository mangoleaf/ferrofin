//! An item's images list in one order everywhere, over the real router and
//! composition root: `BackdropImageTags[i]` (and `/Items/{id}/Images`) name
//! the file `/Items/{id}/Images/Backdrop/{i}` serves.
//!
//! Upstream reads an item's images through one `Include(e => e.Images!.
//! OrderBy(i => i.Id))` (v12.2 `BaseItemRepository.QueryBuilding.cs:274`), so
//! its DTO and its by-index routes cannot disagree. Ferrofin's readers are
//! separate queries; they must share the order (type, then `rowid`), or rows
//! whose ids do not sort in insertion order (adopted Jellyfin rows, uploads)
//! put one file's tag on another file's index.
//!
//! And what the metadata editor's save records of those images: it measures
//! each one and drops a row whose file is gone, as upstream's `UpdateItem`
//! does through `UpdateToRepositoryAsync(MetadataEdit)` (v12.4
//! `LibraryManager.RunMetadataSavers` → `UpdateImagesAsync`, forced from
//! `ImageUpdate` up), what the image list brings up to date before it answers
//! (`UpdateImagesAsync`, not forced), and the uploads and reorders upstream
//! refuses or answers otherwise: a Chapter upload, a Chapter reorder, a
//! reorder whose file is gone (gl-2214).

use std::path::PathBuf;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_server::config::Config;
use ferrofin_server::state::build_app_state;
use ferrofin_traits::library::ScanTrigger;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "image-order-admin-pw";
const MOVIE: &str = "movies/Crimson Square (1963)/Crimson Square (1963).mkv";
/// `BaseItemImageInfos.ImageType` of a primary image.
const PRIMARY: i32 = 0;
/// `BaseItemImageInfos.ImageType` of a backdrop.
const BACKDROP: i32 = 2;
/// A decodable 4×2 PNG.
const WIDE_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x08, 0x02, 0x00, 0x00, 0x00, 0xf0, 0xca, 0xea,
    0x34, 0x00, 0x00, 0x00, 0x10, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0x00,
    0x47, 0x0c, 0xc8, 0x1c, 0x00, 0x6f, 0xaa, 0x07, 0xf9, 0x80, 0xdc, 0x00, 0x28, 0x00, 0x00, 0x00,
    0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// A booted server that scanned one movie, its database, and a session.
struct Fixture {
    _wired: ferrofin_server::state::WiredApp,
    temp: tempfile::TempDir,
    db: Database,
    router: axum::Router,
    token: String,
    user: String,
    movie: String,
}

async fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("temp dir");
    for d in ["config", "data", "cache"] {
        std::fs::create_dir_all(temp.path().join(d)).expect("dir");
    }
    let config = Config {
        server_name: "ferrofin-item-image-order".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(temp.path())
    };
    let movie_path = temp.path().join(MOVIE);
    std::fs::create_dir_all(movie_path.parent().expect("parent")).expect("dir");
    std::fs::write(&movie_path, b"").expect("movie");
    let db = Database::connect(&config.database_url())
        .await
        .expect("open db");
    db.run_migrations().await.expect("migrations");
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: PathBuf::from("ffmpeg"),
        ffprobe: PathBuf::from("ffprobe"),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown_tx)
        .await
        .expect("wire app state");
    ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
        .await
        .expect("seed admin");
    let router = ferrofin_api::create_router(wired.state.clone());
    let login = json_of(
        call(
            &router,
            "POST",
            "/Users/AuthenticateByName",
            None,
            Some(json!({ "Username": ADMIN_USER, "Pw": ADMIN_PASSWORD })),
        )
        .await,
    );
    let token = login["AccessToken"].as_str().expect("token").to_owned();
    let user = login["User"]["Id"].as_str().expect("user id").to_owned();
    let path = encode(&temp.path().join("movies").to_string_lossy());
    let (status, _) = call(
        &router,
        "POST",
        &format!(
            "/Library/VirtualFolders?name=Movies&collectionType=movies&paths={path}&refreshLibrary=false"
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        wired
            .state
            .library
            .run_library_scan(ScanTrigger::Api, None)
            .await
            .expect("scan")
    );
    let items = json_of(
        call(
            &router,
            "GET",
            "/Items?recursive=true&includeItemTypes=Movie",
            Some(&token),
            None,
        )
        .await,
    );
    let movie = items["Items"][0]["Id"]
        .as_str()
        .expect("the scanned movie")
        .to_owned();
    Fixture {
        _wired: wired,
        temp,
        db,
        router,
        token,
        user,
        movie,
    }
}

#[tokio::test]
async fn backdrop_tags_name_the_files_served_by_index() {
    // `_wired` stays bound: dropping it would stop the server's services.
    let Fixture {
        _wired,
        temp,
        db,
        router,
        token,
        user,
        movie,
    } = fixture().await;

    // Inserted a, b, c; their ids sort b, c, a, as adopted rows' may.
    let mut files = Vec::new();
    for (row_id, name) in [(3_u128, "a"), (1, "b"), (2, "c")] {
        let file = temp.path().join(format!("{name}.jpg"));
        std::fs::write(&file, name).expect("backdrop");
        sql::query(
            r#"INSERT INTO "BaseItemImageInfos" ("Id","ItemId","ImageType","Path","Width","Height")
               VALUES (?1,?2,?3,?4,0,0)"#,
        )
        .bind(guid_to_db(Uuid::from_u128(row_id)))
        .bind(guid_to_db(Uuid::parse_str(&movie).expect("id")))
        .bind(BACKDROP)
        .bind(file.to_string_lossy().as_ref())
        .execute(db.pool())
        .await
        .expect("insert backdrop");
        files.push(file.to_string_lossy().into_owned());
    }

    let mut served = Vec::new();
    for index in 0..3 {
        let (status, bytes) = call(
            &router,
            "GET",
            &format!("/Items/{movie}/Images/Backdrop/{index}"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        served.push(String::from_utf8(bytes.to_vec()).expect("utf-8"));
    }
    assert_eq!(served, ["a", "b", "c"], "by index, in insertion order");

    let infos = json_of(
        call(
            &router,
            "GET",
            &format!("/Items/{movie}/Images"),
            Some(&token),
            None,
        )
        .await,
    );
    let backdrops: Vec<&Value> = infos
        .as_array()
        .expect("image infos")
        .iter()
        .filter(|info| info["ImageType"] == "Backdrop")
        .collect();
    let paths: Vec<&str> = backdrops
        .iter()
        .map(|info| info["Path"].as_str().expect("path"))
        .collect();
    assert_eq!(paths, files, "/Images lists them in served order");
    let tags: Vec<&str> = backdrops
        .iter()
        .map(|info| info["ImageTag"].as_str().expect("tag"))
        .collect();

    let detail = json_of(
        call(
            &router,
            "GET",
            &format!("/Users/{user}/Items/{movie}"),
            Some(&token),
            None,
        )
        .await,
    );
    assert_eq!(detail["BackdropImageTags"], json!(tags), "item detail");
    let page = json_of(
        call(
            &router,
            "GET",
            &format!("/Items?ids={movie}"),
            Some(&token),
            None,
        )
        .await,
    );
    assert_eq!(
        page["Items"][0]["BackdropImageTags"],
        json!(tags),
        "item page"
    );
}

#[tokio::test]
async fn a_metadata_edit_measures_the_images_and_drops_a_missing_one() {
    let Fixture {
        _wired,
        temp,
        db,
        router,
        token,
        movie,
        ..
    } = fixture().await;
    // Stored unmeasured, as an adopted or hand-added row may be.
    let poster = temp.path().join("poster.png");
    std::fs::write(&poster, WIDE_PNG).expect("poster");
    let gone = temp.path().join("gone.jpg");
    for (row_id, image_type, file) in [(1_u128, PRIMARY, &poster), (2, BACKDROP, &gone)] {
        sql::query(
            r#"INSERT INTO "BaseItemImageInfos" ("Id","ItemId","ImageType","Path","Width","Height")
               VALUES (?1,?2,?3,?4,0,0)"#,
        )
        .bind(guid_to_db(Uuid::from_u128(row_id)))
        .bind(guid_to_db(Uuid::parse_str(&movie).expect("id")))
        .bind(image_type)
        .bind(file.to_string_lossy().as_ref())
        .execute(db.pool())
        .await
        .expect("insert image");
    }

    let (status, body) = call(
        &router,
        "POST",
        &format!("/Items/{movie}"),
        Some(&token),
        Some(json!({ "Name": "Crimson Square", "Overview": "Edited." })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );

    let infos = json_of(
        call(
            &router,
            "GET",
            &format!("/Items/{movie}/Images"),
            Some(&token),
            None,
        )
        .await,
    );
    let infos = infos.as_array().expect("image infos");
    let of = |file: &std::path::Path| {
        infos
            .iter()
            .find(|info| info["Path"].as_str() == Some(file.to_string_lossy().as_ref()))
    };
    let primary = of(&poster).expect("the poster's row stays");
    assert_eq!(
        (&primary["Width"], &primary["Height"]),
        (&json!(4), &json!(2)),
        "measured: {primary}"
    );
    assert!(
        primary["BlurHash"]
            .as_str()
            .is_some_and(|hash| !hash.is_empty()),
        "blurhash computed: {primary}"
    );
    assert!(
        of(&gone).is_none(),
        "the missing file's row is dropped: {infos:?}"
    );
}

/// `GET /Items/{id}/Images` brings the images up to date before it answers,
/// as upstream's `GetItemImageInfos` does through `UpdateImagesAsync` (not
/// forced): a file whose write time moved is measured again, so the answer
/// carries its new blurhash and the row its file's date, and a row whose file
/// is gone is listed once, with size 0, and then dropped (both measured on
/// stock 12.4).
#[tokio::test]
async fn the_image_list_brings_the_images_up_to_date_first() {
    let Fixture {
        _wired,
        temp,
        db,
        router,
        token,
        movie,
        ..
    } = fixture().await;
    let poster = temp.path().join("poster.png");
    std::fs::write(&poster, WIDE_PNG).expect("poster");
    let gone = temp.path().join("gone.jpg");
    // Both measured long ago; the poster's file has been written since.
    for (row_id, image_type, file) in [(1_u128, PRIMARY, &poster), (2, BACKDROP, &gone)] {
        sql::query(
            r#"INSERT INTO "BaseItemImageInfos"
                ("Id","ItemId","ImageType","Path","Width","Height","Blurhash","DateModified")
               VALUES (?1,?2,?3,?4,4,2,'stale','2001-01-01 00:00:00')"#,
        )
        .bind(guid_to_db(Uuid::from_u128(row_id)))
        .bind(guid_to_db(Uuid::parse_str(&movie).expect("id")))
        .bind(image_type)
        .bind(file.to_string_lossy().as_ref())
        .execute(db.pool())
        .await
        .expect("insert image");
    }
    let list = || async {
        json_of(
            call(
                &router,
                "GET",
                &format!("/Items/{movie}/Images"),
                Some(&token),
                None,
            )
            .await,
        )
    };
    let of = |infos: &Value, file: &std::path::Path| {
        infos
            .as_array()
            .expect("image infos")
            .iter()
            .find(|info| info["Path"].as_str() == Some(file.to_string_lossy().as_ref()))
            .cloned()
    };

    let first = list().await;
    let primary = of(&first, &poster).expect("the poster is listed");
    assert!(
        primary["BlurHash"]
            .as_str()
            .is_some_and(|hash| !hash.is_empty() && hash != "stale"),
        "measured again: {primary}"
    );
    let stored: String =
        sql::query_scalar(r#"SELECT "DateModified" FROM "BaseItemImageInfos" WHERE "Path" = ?1"#)
            .bind(poster.to_string_lossy().as_ref())
            .fetch_one(db.pool())
            .await
            .expect("the poster's row");
    assert!(!stored.starts_with("2001-"), "dated by its file: {stored}");
    let missing = of(&first, &gone).expect("the gone file is listed once");
    assert_eq!(missing["Size"], 0, "{missing}");

    let second = list().await;
    assert!(of(&second, &poster).is_some());
    assert!(of(&second, &gone).is_none(), "then dropped: {second}");
}

/// A Chapter upload is refused before anything is written: upstream's
/// `ImageSaver.SaveImage` counts `GetImages(Chapter)`, which throws
/// `ArgumentException` ("No image info for chapter images"), a 400 (measured on
/// stock 12.4).
#[tokio::test]
async fn a_chapter_upload_is_refused_before_anything_is_written() {
    use base64::Engine as _;
    let Fixture {
        _wired,
        temp,
        db,
        router,
        token,
        movie,
        ..
    } = fixture().await;
    let body = base64::engine::general_purpose::STANDARD.encode(WIDE_PNG);
    let (status, bytes) = upload(
        &router,
        &format!("/Items/{movie}/Images/Chapter"),
        &token,
        "image/png",
        body,
    )
    .await;
    assert_eq!(
        (status, String::from_utf8_lossy(&bytes).as_ref()),
        (StatusCode::BAD_REQUEST, "Error processing request.")
    );
    let rows: i64 =
        sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItemImageInfos" WHERE "ItemId" = ?1"#)
            .bind(guid_to_db(Uuid::parse_str(&movie).expect("id")))
            .fetch_one(db.pool())
            .await
            .expect("count");
    assert_eq!(rows, 0, "no image row");
    assert!(
        files_named(temp.path(), "chapter").is_empty(),
        "no file written"
    );
}

/// A Chapter reorder exchanges the two chapters' image files, as upstream's
/// `SwapImagesAsync` does over `GetImageInfo(Chapter, index)`, and leaves each
/// chapter's `ImageDateModified` (so its tag) as it was.
#[tokio::test]
async fn a_chapter_reorder_exchanges_the_chapters_files() {
    let Fixture {
        _wired,
        temp,
        db,
        router,
        token,
        movie,
        ..
    } = fixture().await;
    let mut files = Vec::new();
    for (index, name) in [(0_i32, "first"), (1, "second")] {
        let file = temp.path().join(format!("{name}.jpg"));
        std::fs::write(&file, name).expect("chapter image");
        sql::query(
            r#"INSERT INTO "Chapters"
                ("ItemId","ChapterIndex","StartPositionTicks","Name","ImagePath","ImageDateModified")
               VALUES (?1,?2,?3,?4,?5,'2001-01-01 00:00:00')"#,
        )
        .bind(guid_to_db(Uuid::parse_str(&movie).expect("id")))
        .bind(index)
        .bind(i64::from(index) * 10_000_000)
        .bind(name)
        .bind(file.to_string_lossy().as_ref())
        .execute(db.pool())
        .await
        .expect("insert chapter");
        files.push(file);
    }

    let (status, body) = call(
        &router,
        "POST",
        &format!("/Items/{movie}/Images/Chapter/0/Index?newIndex=1"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let contents: Vec<String> = files
        .iter()
        .map(|file| std::fs::read_to_string(file).expect("chapter image"))
        .collect();
    assert_eq!(contents, ["second", "first"], "the files are exchanged");
    let dates: Vec<String> =
        sql::query_scalar(r#"SELECT "ImageDateModified" FROM "Chapters" ORDER BY "ChapterIndex""#)
            .fetch_all(db.pool())
            .await
            .expect("chapters");
    assert_eq!(
        dates, ["2001-01-01 00:00:00"; 2],
        "the chapters' dates stay"
    );

    // A chapter that does not exist is nothing to do, as GetChapter's null is.
    let (status, _) = call(
        &router,
        "POST",
        &format!("/Items/{movie}/Images/Chapter/0/Index?newIndex=5"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let unchanged: Vec<String> = files
        .iter()
        .map(|file| std::fs::read_to_string(file).expect("chapter image"))
        .collect();
    assert_eq!(unchanged, ["second", "first"], "nothing exchanged");
}

/// A reorder whose file is gone is a 404, as upstream's `File.Copy` throws
/// `FileNotFoundException`, and the file it read first is put back.
#[tokio::test]
async fn a_reorder_whose_file_is_gone_is_404() {
    let Fixture {
        _wired,
        temp,
        db,
        router,
        token,
        movie,
        ..
    } = fixture().await;
    let present = temp.path().join("present.jpg");
    std::fs::write(&present, "present").expect("backdrop");
    let gone = temp.path().join("gone.jpg");
    for (row_id, file) in [(1_u128, &present), (2, &gone)] {
        sql::query(
            r#"INSERT INTO "BaseItemImageInfos" ("Id","ItemId","ImageType","Path","Width","Height")
               VALUES (?1,?2,?3,?4,0,0)"#,
        )
        .bind(guid_to_db(Uuid::from_u128(row_id)))
        .bind(guid_to_db(Uuid::parse_str(&movie).expect("id")))
        .bind(BACKDROP)
        .bind(file.to_string_lossy().as_ref())
        .execute(db.pool())
        .await
        .expect("insert backdrop");
    }

    let (status, body) = call(
        &router,
        "POST",
        &format!("/Items/{movie}/Images/Backdrop/0/Index?newIndex=1"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        (status, String::from_utf8_lossy(&body).as_ref()),
        (StatusCode::NOT_FOUND, "Error processing request.")
    );
    assert_eq!(
        std::fs::read_to_string(&present).expect("backdrop"),
        "present"
    );
}

/// Sends a base64 image upload as `token`, with `content_type`.
async fn upload(
    router: &axum::Router,
    uri: &str,
    token: &str,
    content_type: &str,
    body: String,
) -> (StatusCode, Bytes) {
    let ident = r#"Client="test", Device="d", DeviceId="image-order", Version="1""#;
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(
            header::AUTHORIZATION,
            format!(r#"MediaBrowser Token="{token}", {ident}"#),
        )
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .expect("request");
    let res = router.clone().oneshot(req).await.expect("response");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, bytes)
}

/// The files under `dir`, at any depth, whose name starts with `prefix`.
fn files_named(dir: &std::path::Path, prefix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_named(&path, prefix));
        } else if entry.file_name().to_string_lossy().starts_with(prefix) {
            found.push(path);
        }
    }
    found
}

/// Sends one request as `token` and returns status + raw body.
async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Bytes) {
    let ident = r#"Client="test", Device="d", DeviceId="image-order", Version="1""#;
    let req = Request::builder().method(method).uri(uri).header(
        header::AUTHORIZATION,
        match token {
            Some(t) => format!(r#"MediaBrowser Token="{t}", {ident}"#),
            None => format!("MediaBrowser {ident}"),
        },
    );
    let req = match body {
        Some(v) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&v).expect("body")))
            .expect("request"),
        None => req.body(Body::empty()).expect("request"),
    };
    let res = router.clone().oneshot(req).await.expect("response");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, bytes)
}

/// The JSON body of a `200`.
fn json_of((status, bytes): (StatusCode, Bytes)) -> Value {
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).expect("json")
}

/// Percent-encodes a path for a query string.
fn encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}
