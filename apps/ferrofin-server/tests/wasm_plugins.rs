//! Server-level integration test for Tier-1b WASM plugins: the full vertical,
//! over real HTTP semantics (`tower` oneshot against the real router).
//!
//! A `ferrofin:plugin@0.2.0` component (the shared inline-WAT fixture from
//! `ferrofin-wasm` — no committed `.wasm`, no wasm toolchain needed) is
//! dropped into `{data_dir}/plugins/` before boot. The test then proves the
//! plan's E1 claim — "to the API a WASM plugin is indistinguishable from a
//! compiled-in one":
//!
//! 1. `GET  /Plugins` — the WASM plugin is listed with its guest-reported
//!    identity.
//! 2. `GET  /Plugins/{id}/Configuration` — the guest's default config JSON.
//! 3. `GET  /ScheduledTasks` — the guest's tasks appear in the registry.
//! 4. `POST /ScheduledTasks/Running/{taskId}` — the always-ok guest task
//!    runs to a `Completed` result through the real task manager.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_db::test_support::file_db;
use ferrofin_server::config::Config;
use ferrofin_server::state::build_app_state;
use tower::ServiceExt as _;

const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "wasm-plugins-pw";

/// The fixture plugin's guest-reported id (from `TEST_FIXTURE_WAT`).
const PLUGIN_ID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff";

const CLIENT_AUTH: &str = "MediaBrowser Client=\"wasm-test\", Device=\"test\", \
                           DeviceId=\"wasm-test-1\", Version=\"1.0\"";

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("json body")
}

#[tokio::test]
// One linear client flow (boot → auth → list → config → run → poll); splitting
// it would only scatter the sequence the test exists to prove.
#[allow(clippy::too_many_lines)]
async fn wasm_plugin_surfaces_on_plugins_api_and_its_task_runs() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path();
    std::fs::create_dir_all(root.join("config")).unwrap();

    // Install the fixture component the way a user would: a .wasm file in
    // {data_dir}/plugins, present before boot.
    let plugins_dir = root.join("data").join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    let component = wat::parse_str(ferrofin_wasm::TEST_FIXTURE_WAT).expect("fixture compiles");
    std::fs::write(plugins_dir.join("hello.wasm"), component).unwrap();

    let config = Config {
        server_name: "ferrofin-wasm-test".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(root)
    };

    let db = file_db(&config.database_path()).await;
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: std::path::PathBuf::from("ffmpeg"),
        ffprobe: std::path::PathBuf::from("ffprobe"),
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

    // Authenticate the seeded admin.
    let auth = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Users/AuthenticateByName")
                .header(header::AUTHORIZATION, CLIENT_AUTH)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "Username": ADMIN_USER, "Pw": ADMIN_PASSWORD }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth.status(), StatusCode::OK);
    let token = body_json(auth).await["AccessToken"]
        .as_str()
        .expect("access token")
        .to_owned();
    let bearer = format!("{CLIENT_AUTH}, Token=\"{token}\"");
    let get = |uri: &str| {
        Request::builder()
            .uri(uri)
            .header(header::AUTHORIZATION, bearer.clone())
            .body(Body::empty())
            .unwrap()
    };

    // 1. The WASM plugin is listed on /Plugins with its guest identity.
    let plugins = router.clone().oneshot(get("/Plugins")).await.unwrap();
    assert_eq!(plugins.status(), StatusCode::OK);
    let plugins = body_json(plugins).await;
    let entry = plugins
        .as_array()
        .expect("plugin list")
        .iter()
        .find(|p| {
            p["Id"].as_str().unwrap_or_default() == PLUGIN_ID.replace('-', "")
                || p["Id"].as_str().unwrap_or_default() == PLUGIN_ID
        })
        .unwrap_or_else(|| panic!("wasm plugin missing from /Plugins: {plugins}"))
        .clone();
    assert_eq!(entry["Name"], "Hello");
    assert_eq!(entry["Version"], "1.2.3");

    // 2. Its configuration endpoint serves the guest's default config.
    let config_uri = format!("/Plugins/{PLUGIN_ID}/Configuration");
    let cfg = router.clone().oneshot(get(&config_uri)).await.unwrap();
    assert_eq!(cfg.status(), StatusCode::OK, "plugin config is fetchable");
    assert_eq!(body_json(cfg).await["a"], 1, "guest default config served");

    // 2b. The guest's authored settings page surfaces on the dashboard
    //     discovery endpoint tagged with the plugin id (this is exactly how
    //     jellyfin-web decides to show a Settings button), and its bytes are
    //     served under both spellings jellyfin-web uses.
    let pages = router
        .clone()
        .oneshot(get("/web/ConfigurationPages"))
        .await
        .unwrap();
    assert_eq!(pages.status(), StatusCode::OK);
    let pages = body_json(pages).await;
    let page = pages
        .as_array()
        .expect("page list")
        .iter()
        .find(|p| p["Name"] == "fixture-page")
        .unwrap_or_else(|| panic!("fixture page missing from /web/ConfigurationPages: {pages}"))
        .clone();
    assert_eq!(
        page["PluginId"].as_str().map(|s| s.replace('-', "")),
        Some(PLUGIN_ID.replace('-', "")),
        "page is tagged with the plugin id jellyfin-web matches on"
    );
    assert_eq!(page["DisplayName"], "Hello", "labeled with the plugin name");
    let body = router
        .clone()
        .oneshot(get("/web/configurationpage?name=fixture-page"))
        .await
        .unwrap();
    assert_eq!(body.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(body.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&bytes),
        "<div data-role=\"page\">fixture</div>",
        "authored page bytes served verbatim"
    );

    // 2c. The plugin's own URL space routes into the guest: authenticated
    //     and ANONYMOUS callers both reach handle-request (assets load via
    //     plain script tags), and the guest's response comes back verbatim.
    let ping = router
        .clone()
        .oneshot(get(&format!("/Plugins/{PLUGIN_ID}/web/ping")))
        .await
        .unwrap();
    assert_eq!(ping.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(ping.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"pong", "guest response body verbatim");
    let anon = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/Plugins/{PLUGIN_ID}/web/ping"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::OK, "anonymous reaches the guest");
    // Unknown plugin id in the same space → 404, not a guest call.
    let unknown = router
        .clone()
        .oneshot(get(&format!(
            "/Plugins/{}/web/ping",
            uuid::Uuid::from_u128(0xdead)
        )))
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    // 2d. The guest's declared web transform is registered into the
    //     transformation pipeline and actually rewrites matching content.
    assert!(
        wired
            .file_transformations
            .needs_transformation("fixture.txt")
            .await,
        "fixture transform registered for its pattern"
    );
    assert_eq!(
        wired
            .file_transformations
            .run_transformation("fixture.txt", "xxAAAyy".to_owned())
            .await,
        "xxBBByy",
        "declared literal search/replace applied"
    );

    // 3. The guest's tasks are in the scheduled-task registry.
    let tasks = router
        .clone()
        .oneshot(get("/ScheduledTasks"))
        .await
        .unwrap();
    assert_eq!(tasks.status(), StatusCode::OK);
    let tasks = body_json(tasks).await;
    let ok_task = tasks
        .as_array()
        .expect("task list")
        .iter()
        .find(|t| {
            t["Key"]
                .as_str()
                .is_some_and(|k| k.starts_with("wasm-") && k.ends_with("-ok"))
        })
        .unwrap_or_else(|| panic!("wasm 'ok' task missing from /ScheduledTasks"))
        .clone();
    assert_eq!(ok_task["Name"], "Okay");
    assert_eq!(ok_task["Category"], "Test");
    let task_id = ok_task["Id"].as_str().expect("task id").to_owned();

    // 4. Run it through the real task manager and poll to a Completed result.
    let run = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/ScheduledTasks/Running/{task_id}"))
                .header(header::AUTHORIZATION, bearer.clone())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(run.status(), StatusCode::NO_CONTENT, "task run accepted");

    let mut completed = None;
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let info = router
            .clone()
            .oneshot(get(&format!("/ScheduledTasks/{task_id}")))
            .await
            .unwrap();
        assert_eq!(info.status(), StatusCode::OK);
        let info = body_json(info).await;
        if let Some(status) = info["LastExecutionResult"]["Status"].as_str() {
            completed = Some((status.to_owned(), info));
            break;
        }
    }
    let (status, info) = completed.expect("task produced a result within 5s");
    assert_eq!(
        status, "Completed",
        "the wasm task must complete successfully: {info}"
    );

    // Keep the temp dir (DB + plugin file) alive to the end.
    drop(Arc::new(temp));
}

/// A tiny multi-request loopback HTTP server for the repository flow:
/// `/manifest.json` and `/plugin.wasm` until the sender drops.
fn repo_server(
    manifest_for: impl FnOnce(&str) -> String,
    artifact: Vec<u8>,
) -> (String, std::sync::mpsc::Sender<()>) {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let manifest = manifest_for(&format!("http://{addr}"));
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        loop {
            if stop_rx.try_recv().is_ok() {
                break;
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let body: &[u8] = if request.contains("/plugin.wasm") {
                        &artifact
                    } else {
                        manifest.as_bytes()
                    };
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    );
                    let _ = stream.write_all(body);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}"), stop_tx)
}

/// The full Jellyfin repository-install flow over the real router, with the
/// REAL artifact validator: add a repository → the catalog lists its package
/// → install → the .wasm is staged in {data_dir}/plugins and SystemInfo
/// reports HasPendingRestart (the plugin activates on the next boot).
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn repository_install_stages_plugin_and_flags_restart() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path();
    std::fs::create_dir_all(root.join("config")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();

    // The "repository": the shared WAT fixture as the released artifact.
    let artifact = wat::parse_str(ferrofin_wasm::TEST_FIXTURE_WAT).expect("fixture compiles");
    let md5 = ferrofin_common::extensions::md5_hex(&artifact);
    let (repo_base, _stop) = repo_server(
        |base| {
            format!(
                r#"[{{"name":"HelloFixture","description":"d","overview":"o","owner":"tester",
                    "category":"General","guid":"{PLUGIN_ID}",
                    "versions":[{{"version":"1.2.3","targetAbi":"{abi}",
                      "sourceUrl":"{base}/plugin.wasm","checksum":"{md5}",
                      "repositoryName":"loop","repositoryUrl":"{base}/manifest.json"}}]}}]"#,
                abi = ferrofin_wasm::PLUGIN_ABI,
            )
        },
        artifact.clone(),
    );

    let config = Config {
        server_name: "ferrofin-repo-install-test".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(root)
    };
    let db = file_db(&config.database_path()).await;
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: std::path::PathBuf::from("ffmpeg"),
        ffprobe: std::path::PathBuf::from("ffprobe"),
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

    // Authenticate.
    let auth = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Users/AuthenticateByName")
                .header(header::AUTHORIZATION, CLIENT_AUTH)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "Username": ADMIN_USER, "Pw": ADMIN_PASSWORD }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth.status(), StatusCode::OK);
    let token = body_json(auth).await["AccessToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let bearer = format!("{CLIENT_AUTH}, Token=\"{token}\"");

    // 1. Register the repository (what the admin does in the dashboard).
    let set_repos = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Repositories")
                .header(header::AUTHORIZATION, bearer.clone())
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!([{
                        "Name": "loop", "Url": format!("{repo_base}/manifest.json"), "Enabled": true
                    }])
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(set_repos.status(), StatusCode::NO_CONTENT);

    // 2. The catalog lists the repository's package.
    let packages = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/Packages")
                .header(header::AUTHORIZATION, bearer.clone())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(packages.status(), StatusCode::OK);
    let packages = body_json(packages).await;
    assert!(
        packages
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "HelloFixture"),
        "catalog lists the repo package: {packages}"
    );

    // 3. Install (jellyfin-web's call, guid included).
    let install = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/Packages/Installed/HelloFixture?assemblyGuid={PLUGIN_ID}&version=1.2.3"
                ))
                .header(header::AUTHORIZATION, bearer.clone())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(install.status(), StatusCode::NO_CONTENT, "install succeeds");

    // 4. The artifact is staged where the WASM host loads from…
    let staged = root
        .join("data")
        .join("plugins")
        .join(format!("{PLUGIN_ID}.wasm"));
    assert_eq!(std::fs::read(&staged).unwrap(), artifact, "artifact staged");

    // …and the server reports a pending restart (Jellyfin's activation model).
    let info = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/System/Info")
                .header(header::AUTHORIZATION, bearer.clone())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(info.status(), StatusCode::OK);
    let info = body_json(info).await;
    assert_eq!(
        info["HasPendingRestart"], true,
        "restart-required surfaces in SystemInfo: {info}"
    );
    // …and lists the installation (`InstallationManager.CompletedInstallations`,
    // gl-1776), as `GetCompatibleVersions` built it.
    let completed = info["CompletedInstallations"].as_array().expect("an array");
    assert_eq!(completed.len(), 1, "{info}");
    let installation = &completed[0];
    // Jellyfin's `JsonGuidConverter` writes a GUID without dashes.
    let guid = PLUGIN_ID.replace('-', "");
    assert_eq!(installation["Guid"], guid);
    assert_eq!(installation["Name"], "HelloFixture");
    assert_eq!(installation["Version"], "1.2.3");
    assert_eq!(
        installation["SourceUrl"],
        format!("{repo_base}/plugin.wasm")
    );
    assert_eq!(installation["Checksum"], md5);
    assert_eq!(installation["PackageInfo"]["guid"], guid);
    assert_eq!(
        installation["PackageInfo"]["versions"][0]["version"],
        "1.2.3"
    );

    drop(Arc::new(temp));
}

/// The second fixture plugin's id.
const OTHER_ID: &str = "11111111-1111-1111-1111-111111111111";

/// Two fixture plugins in `{data_dir}/plugins`, `hello.wasm` (`PLUGIN_ID`)
/// and `other.wasm` (`OTHER_ID`), with `hello.wasm` marked in `state.json` as
/// an uninstall that could not delete it marks it. Returns the plugins
/// directory.
fn stage_a_marked_plugin(root: &std::path::Path) -> std::path::PathBuf {
    let plugins_dir = root.join("data").join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    for (name, wat) in [
        ("hello.wasm", ferrofin_wasm::TEST_FIXTURE_WAT.to_owned()),
        (
            "other.wasm",
            ferrofin_wasm::TEST_FIXTURE_WAT.replace(PLUGIN_ID, OTHER_ID),
        ),
    ] {
        std::fs::write(
            plugins_dir.join(name),
            wat::parse_str(wat).expect("fixture compiles"),
        )
        .unwrap();
    }
    let state_dir = root.join("config").join("plugins");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(
        state_dir.join("state.json"),
        serde_json::json!({ "delete_on_startup": [std::ffi::OsString::from("hello.wasm")] })
            .to_string(),
    )
    .unwrap();
    plugins_dir
}

/// Boots the server on `config`.
async fn wire(config: &Config) -> ferrofin_server::state::WiredApp {
    let db = file_db(&config.database_path()).await;
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: std::path::PathBuf::from("ffmpeg"),
        ffprobe: std::path::PathBuf::from("ffprobe"),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
    build_app_state(&db, config, &ffmpeg, None, shutdown_tx)
        .await
        .expect("wire app state")
}

/// Boots the server on `root` and returns which fixture plugins it registered.
async fn boot_and_list_fixture_plugins(root: &std::path::Path) -> Vec<String> {
    let wired = wire(&Config::test_stub(root)).await;
    wired
        .state
        .plugins
        .list_plugins()
        .await
        .expect("plugins")
        .into_iter()
        .map(|plugin| plugin.id.to_string())
        .filter(|id| [PLUGIN_ID, OTHER_ID].contains(&id.as_str()))
        .collect()
}

/// A plugin file an uninstall could not delete is marked in `state.json`
/// (`PluginStatus.Deleted`), and the next start deletes it before the WASM
/// host loads the directory, so the plugin is never registered
/// (`PluginManager.LoadAssemblies`). A file no uninstall marked still loads.
#[tokio::test]
async fn a_plugin_file_an_uninstall_marked_is_deleted_at_the_start() {
    let temp = tempfile::tempdir().expect("temp dir");
    let plugins_dir = stage_a_marked_plugin(temp.path());

    let registered = boot_and_list_fixture_plugins(temp.path()).await;
    assert!(
        !plugins_dir.join("hello.wasm").exists(),
        "deleted at the start"
    );
    assert_eq!(registered, [OTHER_ID]);
}

/// A marked file the start still cannot delete stays marked and is not
/// loaded (`PluginStatus.Deleted`: "It will not be loaded, if unable to do
/// so").
#[cfg(unix)]
#[tokio::test]
async fn a_marked_plugin_file_the_start_cannot_delete_is_not_loaded() {
    use std::os::unix::fs::PermissionsExt as _;
    let temp = tempfile::tempdir().expect("temp dir");
    let plugins_dir = stage_a_marked_plugin(temp.path());
    // Gives the directory back, so the test's clean-up can remove it.
    let _restore = std::mem::DropGuard::new(&plugins_dir, |dir| {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
    });
    std::fs::set_permissions(&plugins_dir, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    if std::fs::write(plugins_dir.join("probe"), b"").is_ok() {
        eprintln!("skipped: the plugins directory takes a file at mode 0o555 (running as root?)");
        return;
    }

    let registered = boot_and_list_fixture_plugins(temp.path()).await;
    assert!(plugins_dir.join("hello.wasm").exists());
    assert_eq!(registered, [OTHER_ID], "not loaded");
    let state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(temp.path().join("config/plugins/state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_value::<Vec<std::ffi::OsString>>(state["delete_on_startup"].clone())
            .unwrap(),
        [std::ffi::OsString::from("hello.wasm")],
        "still marked: the next start tries again"
    );
}

/// Sends one request and returns its status and body.
async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let auth = token.map_or_else(
        || CLIENT_AUTH.to_owned(),
        |token| format!("{CLIENT_AUTH}, Token=\"{token}\""),
    );
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, auth)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into_owned().into());
    (status, body)
}

/// Signs in and returns the access token.
async fn sign_in(router: &axum::Router, name: &str, password: &str) -> String {
    let form = serde_json::json!({ "Username": name, "Pw": password });
    // A device of its own: a second sign-in on one device ends the first.
    let request = Request::builder()
        .method("POST")
        .uri("/Users/AuthenticateByName")
        .header(
            header::AUTHORIZATION,
            CLIENT_AUTH.replace("wasm-test-1", name),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(form.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{name} signs in");
    body_json(response).await["AccessToken"]
        .as_str()
        .expect("access token")
        .to_owned()
}

/// A page a plugin keeps for administrators or signed-in users is refused to
/// everyone else before the plugin runs, however the path is written. The
/// fixture answers any request it gets with `200` and traps on `/b…`, so a
/// `401` or `403` is the server's own.
#[tokio::test]
async fn a_plugin_page_is_refused_to_whoever_it_is_not_for() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path();
    let plugins_dir = root.join("data").join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    let component = wat::parse_str(ferrofin_wasm::TEST_FIXTURE_WAT).expect("fixture compiles");
    std::fs::write(plugins_dir.join("hello.wasm"), component).unwrap();
    let config = Config {
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(root)
    };
    let wired = wire(&config).await;
    ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
        .await
        .expect("seed admin");
    let router = ferrofin_api::create_router(wired.state.clone());
    let admin = sign_in(&router, ADMIN_USER, ADMIN_PASSWORD).await;
    let carol = serde_json::json!({ "Name": "carol", "Password": "carol-pw" });
    let (status, body) = send(&router, "POST", "/Users/New", Some(&admin), Some(carol)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let carol = sign_in(&router, "carol", "carol-pw").await;

    let created = send(&router, "POST", "/Auth/Keys?app=check", Some(&admin), None).await;
    assert_eq!(created.0, StatusCode::NO_CONTENT, "{}", created.1);
    let (_, keys) = send(&router, "GET", "/Auth/Keys", Some(&admin), None).await;
    let key = keys["Items"][0]["AccessToken"].as_str().expect("API key");

    // (path, anonymous, a wrong token, a user, an administrator and an API key)
    let mut wrong = Vec::new();
    for (path, want) in [
        ("ping", [200, 200, 200, 200]),
        ("adminstuff", [200, 200, 200, 200]),
        ("members", [401, 401, 200, 200]),
        ("members/list?all=1", [401, 401, 200, 200]),
        ("admin", [401, 401, 403, 200]),
        ("admin/users", [401, 401, 403, 200]),
        ("ADMIN", [401, 401, 403, 200]),
        ("x/../admin", [401, 401, 403, 200]),
        ("x/%2e%2e/admin", [401, 401, 403, 200]),
        ("x/..%2Fadmin", [401, 401, 403, 200]),
        ("x%5C..%5Cadmin", [401, 401, 403, 200]),
        ("/admin", [401, 401, 403, 200]),
        ("%61dmin", [401, 401, 403, 200]),
        ("%2561dmin", [401, 401, 403, 200]),
        ("admin%3Fx=1", [401, 401, 403, 200]),
        // The guest would trap, so the refusal came before it ran.
        ("boom/../admin", [401, 401, 403, 500]),
    ] {
        let uri = format!("/Plugins/{PLUGIN_ID}/web/{path}");
        let callers = [None, Some("wrong"), Some(carol.as_str()), Some(&admin)];
        let callers = callers.into_iter().zip(want);
        for (caller, want) in callers.chain([(Some(key), want[3])]) {
            let (status, body) = send(&router, "GET", &uri, caller, None).await;
            if status.as_u16() != want {
                wrong.push(format!("{path}: {status} instead of {want} ({body})"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
