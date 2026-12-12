//! The startup wizard's completed flag survives configuration saves.
//!
//! Once a server is set up, saving the server configuration must never bring
//! back the anonymous setup window (`/Startup/Configuration`,
//! `/Startup/RemoteAccess`, `/Environment/*`, `/Library/VirtualFolders*`): a
//! body that omits `IsStartupWizardCompleted` or sets it to `false` leaves it
//! `true`, and only `POST /Startup/Complete` sets it. The wizard's own
//! anonymous call sequence is unchanged, and completing it scans the libraries
//! it added.
//!
//! Boots the real server over a temp data dir and talks to it over HTTP.

use std::time::Duration;

use ferrofin_server::config::Config;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

#[path = "support/boot.rs"]
mod boot;

const CLIENT: &str =
    r#"MediaBrowser Client="wizard-flag", Device="fixture", DeviceId="wizard-flag", Version="1""#;
const OWNER: &str = "owner";
const OWNER_PASSWORD: &str = "wizard-pw";

/// Ceiling for one request, only to turn a hang into a failure: the wizard's
/// `POST /Startup/User` and every sign-in run Jellyfin's PBKDF2 in an
/// unoptimized build (see `restart.rs`).
const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);

/// How long the scan `POST /Startup/Complete` queues gets to index one file.
const SCAN_DEADLINE: Duration = Duration::from_mins(1);

/// How long a server gets to stop after `POST /System/Shutdown`.
const SHUTDOWN_DEADLINE: Duration = Duration::from_mins(1);

/// How many configuration saves race `POST /Startup/Complete`: enough that
/// some of them queue on the save lock behind it.
const RACING_SAVES: usize = 24;

/// A fresh server, kept alive with its data dir.
struct Server {
    client: reqwest::Client,
    base: String,
    media: std::path::PathBuf,
    tmp: tempfile::TempDir,
    thread: std::thread::JoinHandle<anyhow::Result<()>>,
}

impl Server {
    async fn boot() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let media = tmp.path().join("movies");
        std::fs::create_dir_all(&media).expect("media dir");
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("client");
        let (thread, base, _) = boot::spawn_server(&client, |port| Config {
            port,
            ..Config::test_stub(tmp.path())
        })
        .await;
        Self {
            client,
            base,
            media,
            tmp,
            thread,
        }
    }

    /// Shuts the server down and waits for it, then drops its data dir.
    async fn shutdown(self, auth: &str) {
        let Self {
            client,
            base,
            tmp,
            thread,
            ..
        } = self;
        let status = client
            .post(format!("{base}/System/Shutdown"))
            .header("Authorization", auth)
            .send()
            .await
            .expect("POST /System/Shutdown")
            .status();
        assert_eq!(status, StatusCode::NO_CONTENT, "shutdown");
        tokio::time::timeout(
            SHUTDOWN_DEADLINE,
            tokio::task::spawn_blocking(move || thread.join()),
        )
        .await
        .expect("run returns after shutdown")
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run");
        drop(tmp);
    }

    /// One request; `auth` is the full header (anonymous: the client part only).
    async fn call(
        &self,
        method: Method,
        path: &str,
        auth: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .client
            .request(method.clone(), format!("{}{path}", self.base))
            .header("Authorization", auth.unwrap_or(CLIENT));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let json = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, json)
    }

    async fn anon(&self, method: Method, path: &str, body: Option<Value>) -> StatusCode {
        self.call(method, path, None, body).await.0
    }

    /// Posts `body` verbatim as JSON; returns the status.
    async fn post_raw(&self, path: &str, auth: &str, body: String) -> StatusCode {
        self.client
            .post(format!("{}{path}", self.base))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap_or_else(|e| panic!("POST {path}: {e}"))
            .status()
    }

    /// The wizard's call sequence, anonymous, returning each (call, status).
    async fn run_wizard(&self) -> Vec<(String, StatusCode)> {
        let library = format!(
            "/Library/VirtualFolders?name=Movies&collectionType=movies&refreshLibrary=false&paths={}",
            self.media.display()
        );
        let library_body = json!({"LibraryOptions": {
            "PathInfos": [{"Path": self.media.to_str().expect("utf8 path")}],
            "EnableRealtimeMonitor": false,
            "EnableChapterImageExtraction": false,
            "EnableTrickplayImageExtraction": false,
            "EnableAutomaticSeriesGrouping": false,
            "TypeOptions": []
        }});
        let mut seen = Vec::new();
        let mut step = async |method: Method, path: &str, body: Option<Value>| {
            let (status, answer) = self.call(method.clone(), path, None, body).await;
            seen.push((format!("{method} {path}"), status));
            answer
        };
        step(Method::GET, "/System/Info/Public", None).await;
        let mut config = step(Method::GET, "/Startup/Configuration", None).await;
        config["ServerName"] = json!("Wizard Flag Server");
        config["UICulture"] = json!("en-US");
        step(Method::POST, "/Startup/Configuration", Some(config)).await;
        step(Method::GET, "/Localization/Options", None).await;
        step(Method::GET, "/Startup/User", None).await;
        step(
            Method::POST,
            "/Startup/User",
            Some(json!({"Name": OWNER, "Password": OWNER_PASSWORD})),
        )
        .await;
        step(Method::GET, "/Library/VirtualFolders", None).await;
        step(Method::POST, &library, Some(library_body)).await;
        let mut config = step(Method::GET, "/Startup/Configuration", None).await;
        config["PreferredMetadataLanguage"] = json!("en");
        config["MetadataCountryCode"] = json!("US");
        step(Method::POST, "/Startup/Configuration", Some(config)).await;
        step(
            Method::POST,
            "/Startup/RemoteAccess",
            Some(json!({"EnableRemoteAccess": true})),
        )
        .await;
        step(Method::POST, "/Startup/Complete", None).await;
        seen
    }

    /// The token-bearing header of the wizard's administrator.
    async fn sign_in_owner(&self) -> String {
        self.sign_in(OWNER, OWNER_PASSWORD).await
    }

    /// The token-bearing header of `user`.
    async fn sign_in(&self, user: &str, password: &str) -> String {
        let (status, auth) = self
            .call(
                Method::POST,
                "/Users/AuthenticateByName",
                None,
                Some(json!({"Username": user, "Pw": password})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{user} signs in: {auth}");
        format!(
            "{CLIENT}, Token=\"{}\"",
            auth["AccessToken"].as_str().expect("token")
        )
    }

    /// A server whose wizard ran, with its administrator's header.
    async fn completed() -> (Self, String) {
        let server = Self::boot().await;
        let seen = server.run_wizard().await;
        assert!(
            seen.iter().all(|(_, s)| s.is_success()),
            "the wizard completes: {seen:?}"
        );
        let auth = server.sign_in_owner().await;
        (server, auth)
    }

    async fn configuration(&self, auth: &str) -> Value {
        let (status, config) = self
            .call(Method::GET, "/System/Configuration", Some(auth), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{config}");
        config
    }

    async fn save_configuration(&self, auth: &str, config: Value) {
        let (status, body) = self
            .call(
                Method::POST,
                "/System/Configuration",
                Some(auth),
                Some(config),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "configuration saves: {body}"
        );
    }

    /// The configuration as a JSON object text with its closing brace cut, so
    /// a test can append keys of its own.
    async fn open_configuration_text(&self, auth: &str, drop_flag: bool) -> String {
        let mut config = self.configuration(auth).await;
        if drop_flag {
            config
                .as_object_mut()
                .expect("object")
                .remove("IsStartupWizardCompleted");
        }
        let text = config.to_string();
        text.strip_suffix('}').expect("object text").to_owned()
    }

    /// How many movies and videos the server has indexed.
    async fn video_count(&self, auth: &str) -> Value {
        let (status, items) = self
            .call(
                Method::GET,
                "/Items?Recursive=true&IncludeItemTypes=Movie,Video&Limit=0",
                Some(auth),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "GET /Items: {items}");
        items["TotalRecordCount"].clone()
    }

    async fn public_flag(&self) -> Value {
        self.call(Method::GET, "/System/Info/Public", None, None)
            .await
            .1["StartupWizardCompleted"]
            .clone()
    }

    /// The flag is still set everywhere it is reported, and the anonymous
    /// setup surface answers as it does on a finished install.
    async fn assert_setup_is_closed(&self, auth: &str, what: &str) {
        let config = self.configuration(auth).await;
        assert_eq!(
            config["IsStartupWizardCompleted"],
            json!(true),
            "{what}: the flag was cleared in GET /System/Configuration"
        );
        assert_eq!(
            self.public_flag().await,
            json!(true),
            "{what}: the flag was cleared in GET /System/Info/Public"
        );
        for path in [
            "/Startup/Configuration",
            "/Startup/User",
            "/Environment/Drives",
            "/Library/VirtualFolders",
        ] {
            assert_eq!(
                self.anon(Method::GET, path, None).await,
                StatusCode::UNAUTHORIZED,
                "{what}: the setup window re-opened: anonymous GET {path}"
            );
        }
        assert_eq!(
            self.anon(
                Method::POST,
                "/Startup/User",
                Some(json!({"Name": "intruder", "Password": "x"}))
            )
            .await,
            StatusCode::UNAUTHORIZED,
            "{what}: the setup window re-opened: anonymous POST /Startup/User"
        );
    }
}

/// On a set-up server no configuration save clears the flag: a body that
/// leaves it out, one that sets it `false` (whose other fields still apply), a
/// minimal body, and bodies with other spellings, duplicate keys and wrong
/// value types, whatever status those answer.
#[tokio::test(flavor = "multi_thread")]
async fn configuration_saves_never_clear_the_flag() {
    let (server, auth) = Server::completed().await;
    server
        .assert_setup_is_closed(&auth, "before the saves")
        .await;

    let mut config = server.configuration(&auth).await;
    config
        .as_object_mut()
        .expect("configuration object")
        .remove("IsStartupWizardCompleted");
    server.save_configuration(&auth, config).await;
    server
        .assert_setup_is_closed(&auth, "after a save omitting the flag")
        .await;

    let mut config = server.configuration(&auth).await;
    config["IsStartupWizardCompleted"] = json!(false);
    config["ServerName"] = json!("Renamed By Save");
    server.save_configuration(&auth, config).await;
    assert_eq!(
        server.configuration(&auth).await["ServerName"],
        json!("Renamed By Save"),
        "the other fields of the body are applied"
    );
    server
        .assert_setup_is_closed(&auth, "after a save with the flag false")
        .await;

    server
        .save_configuration(&auth, json!({"ServerName": "Minimal Body"}))
        .await;
    server
        .assert_setup_is_closed(&auth, "after a save of a minimal body")
        .await;

    let without_flag = server.open_configuration_text(&auth, true).await;
    for tail in [
        r#","isstartupwizardcompleted":false}"#,
        r#","ISSTARTUPWIZARDCOMPLETED":false}"#,
        r#","isStartupWizardCompleted":false}"#,
        r#","IsStartupWizardCompleted":false,"IsStartupWizardCompleted":false}"#,
        r#","IsStartupWizardCompleted":true,"IsStartupWizardCompleted":false}"#,
        r#","IsStartupWizardCompleted":false,"IsStartupWizardCompleted":true}"#,
        r#","IsStartupWizardCompleted":"false"}"#,
        r#","IsStartupWizardCompleted":0}"#,
        r#","IsStartupWizardCompleted":null}"#,
        r#","IsStartupWizardCompleted":[]}"#,
        r#","IsStartupWizardCompleted":{}}"#,
        r#","IsStartupWizardCompleted":"False"}"#,
    ] {
        let status = server
            .post_raw(
                "/System/Configuration",
                &auth,
                format!("{without_flag}{tail}"),
            )
            .await;
        assert!(!status.is_server_error(), "{tail}: {status}");
        server
            .assert_setup_is_closed(&auth, &format!("after a save with {tail}"))
            .await;
    }
    for body in [
        "{}",
        "null",
        "[]",
        "",
        "{\"IsStartupWizardCompleted\":false}",
    ] {
        let status = server
            .post_raw("/System/Configuration", &auth, body.to_owned())
            .await;
        assert!(!status.is_server_error(), "{body:?}: {status}");
        server
            .assert_setup_is_closed(&auth, &format!("after a save of {body:?}"))
            .await;
    }
    server.shutdown(&auth).await;
}

/// The jellyfin-web wizard's whole call sequence works anonymously on a fresh
/// install, and the setup calls are refused straight after, with no restart.
/// Completing it scans the library the wizard added without a refresh, as
/// upstream's `LibraryManager.ConfigurationUpdated` does (gl-2053).
#[tokio::test(flavor = "multi_thread")]
async fn the_wizard_sequence_works_anonymously_and_then_closes() {
    let server = Server::boot().await;
    std::fs::write(server.media.join("Wizard Film (2020).mkv"), [0u8; 1024]).expect("movie file");
    assert_eq!(server.public_flag().await, json!(false), "a fresh install");

    let seen = server.run_wizard().await;
    let expected: Vec<(String, StatusCode)> = seen
        .iter()
        .map(|(call, _)| {
            let status = if call.starts_with("GET ") {
                StatusCode::OK
            } else {
                StatusCode::NO_CONTENT
            };
            (call.clone(), status)
        })
        .collect();
    assert_eq!(seen, expected, "status of each wizard call, in order");
    assert_eq!(seen.len(), 12, "{seen:?}");

    assert_eq!(server.public_flag().await, json!(true));
    for path in [
        "/Startup/Configuration",
        "/Environment/Drives",
        "/Library/VirtualFolders",
    ] {
        assert_eq!(
            server.anon(Method::GET, path, None).await,
            StatusCode::UNAUTHORIZED,
            "anonymous GET {path} after Complete"
        );
    }
    for (method, path) in [
        (Method::POST, "/Startup/Complete"),
        (Method::POST, "/Startup/Configuration"),
        (Method::POST, "/Startup/RemoteAccess"),
    ] {
        assert_eq!(
            server.anon(method.clone(), path, Some(json!({}))).await,
            StatusCode::UNAUTHORIZED,
            "anonymous {method} {path} after Complete"
        );
    }

    // What the wizard saved is what the finished server reports.
    let auth = server.sign_in_owner().await;
    let config = server.configuration(&auth).await;
    assert_eq!(config["ServerName"], json!("Wizard Flag Server"));
    assert_eq!(config["PreferredMetadataLanguage"], json!("en"));
    assert_eq!(config["MetadataCountryCode"], json!("US"));
    let (status, folders) = server
        .call(Method::GET, "/Library/VirtualFolders", Some(&auth), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(folders[0]["Name"], json!("Movies"), "{folders}");

    let deadline = std::time::Instant::now() + SCAN_DEADLINE;
    loop {
        let count = server.video_count(&auth).await;
        if count == json!(1) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "completing the wizard did not scan its library: {count} videos indexed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    server.shutdown(&auth).await;
}

/// Before setup completes, the wizard's own configuration save and the
/// administrator's configuration save behave as they do today: the server
/// name lands, and the flag stays false until `POST /Startup/Complete`.
#[tokio::test(flavor = "multi_thread")]
async fn before_setup_completes_saves_do_not_complete_it() {
    let server = Server::boot().await;

    let mut config = server
        .call(Method::GET, "/Startup/Configuration", None, None)
        .await
        .1;
    config["ServerName"] = json!("Before Complete");
    let status = server
        .anon(Method::POST, "/Startup/Configuration", Some(config))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        server
            .call(Method::GET, "/System/Info/Public", None, None)
            .await
            .1["ServerName"],
        json!("Before Complete")
    );
    assert_eq!(server.public_flag().await, json!(false));

    // The passwordless seeded administrator saves a configuration.
    let auth = server.sign_in("admin", "").await;
    let mut config = server.configuration(&auth).await;
    assert_eq!(config["IsStartupWizardCompleted"], json!(false));
    config["ServerName"] = json!("Admin Saved");
    server.save_configuration(&auth, config).await;
    let after = server.configuration(&auth).await;
    assert_eq!(after["ServerName"], json!("Admin Saved"));
    assert_eq!(after["IsStartupWizardCompleted"], json!(false));
    assert_eq!(server.public_flag().await, json!(false));
    server.shutdown(&auth).await;
}

/// Configuration saves racing `POST /Startup/Complete` on a fresh install
/// cannot leave it open once Complete has answered. (The deterministic form
/// of this race is the core unit test on `commit`.)
#[tokio::test(flavor = "multi_thread")]
async fn a_save_racing_complete_cannot_leave_setup_open() {
    let server = Server::boot().await;
    let auth = server.sign_in("admin", "").await;
    let omitted = server.open_configuration_text(&auth, true).await + "}";
    let as_read = server.open_configuration_text(&auth, false).await + "}";
    let complete = server.call(Method::POST, "/Startup/Complete", None, None);
    let saves = (0..RACING_SAVES).map(|i| {
        let body = if i % 2 == 0 {
            omitted.clone()
        } else {
            as_read.clone()
        };
        server.post_raw("/System/Configuration", &auth, body)
    });
    let (done, statuses) = tokio::join!(complete, futures_util::future::join_all(saves));
    assert_eq!(done.0, StatusCode::NO_CONTENT, "Complete");
    assert!(
        statuses.iter().all(|s| *s == StatusCode::NO_CONTENT),
        "{statuses:?}"
    );
    assert_eq!(
        server.public_flag().await,
        json!(true),
        "Complete answered but a racing save left setup open"
    );
    assert_eq!(
        server
            .anon(Method::GET, "/Startup/Configuration", None)
            .await,
        StatusCode::UNAUTHORIZED,
        "the setup window is open after Complete"
    );
    server.shutdown(&auth).await;
}
