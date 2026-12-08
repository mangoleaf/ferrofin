//! The startup wizard's completed flag survives configuration saves.
//!
//! Once a server is set up, saving the server configuration must never bring
//! back the anonymous setup window (`/Startup/*`, `/Environment/*`,
//! `/Library/VirtualFolders*`): a body that omits `IsStartupWizardCompleted`
//! or sets it to `false` leaves it `true`, and only `POST /Startup/Complete`
//! sets it. The wizard's own anonymous call sequence is unchanged.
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

/// A fresh server, kept alive with its data dir.
struct Server {
    client: reqwest::Client,
    base: String,
    media: std::path::PathBuf,
    _tmp: tempfile::TempDir,
    _thread: std::thread::JoinHandle<anyhow::Result<()>>,
}

impl Server {
    async fn boot() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let media = tmp.path().join("movies");
        std::fs::create_dir_all(&media).expect("media dir");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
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
            _tmp: tmp,
            _thread: thread,
        }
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
        let (status, auth) = self
            .call(
                Method::POST,
                "/Users/AuthenticateByName",
                None,
                Some(json!({"Username": OWNER, "Pw": OWNER_PASSWORD})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "owner signs in: {auth}");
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

/// An administrator's save whose body leaves out `IsStartupWizardCompleted`
/// keeps the install completed and the anonymous setup calls refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_configuration_save_without_the_flag_keeps_setup_closed() {
    let (server, auth) = Server::completed().await;
    server
        .assert_setup_is_closed(&auth, "before the save")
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
}

/// The same with an explicit `false`: the flag stays set, the request still
/// succeeds, and the other fields of the body are applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_configuration_save_with_the_flag_false_keeps_setup_closed() {
    let (server, auth) = Server::completed().await;

    let mut config = server.configuration(&auth).await;
    config["IsStartupWizardCompleted"] = json!(false);
    config["ServerName"] = json!("Renamed By Save");
    server.save_configuration(&auth, config).await;

    let after = server.configuration(&auth).await;
    assert_eq!(
        after["ServerName"],
        json!("Renamed By Save"),
        "the other fields of the body are applied"
    );
    server
        .assert_setup_is_closed(&auth, "after a save with the flag false")
        .await;
}

/// A minimal body (only a name) also keeps the flag: the omitted field is
/// not read as "false".
#[tokio::test(flavor = "multi_thread")]
async fn a_minimal_configuration_body_keeps_setup_closed() {
    let (server, auth) = Server::completed().await;
    server
        .save_configuration(&auth, json!({"ServerName": "Minimal Body"}))
        .await;
    server
        .assert_setup_is_closed(&auth, "after a save of a minimal body")
        .await;
}

/// The jellyfin-web wizard's whole call sequence works anonymously on a fresh
/// install, and the setup calls are refused straight after, with no restart.
#[tokio::test(flavor = "multi_thread")]
async fn the_wizard_sequence_works_anonymously_and_then_closes() {
    let server = Server::boot().await;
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
}

/// Saves that change other fields apply them exactly as before, with the flag
/// given as `true` or left out of what the dashboard sends back.
#[tokio::test(flavor = "multi_thread")]
async fn other_configuration_fields_still_apply() {
    let (server, auth) = Server::completed().await;
    let before = server.configuration(&auth).await;
    let metrics = before["EnableMetrics"]
        .as_bool()
        .expect("EnableMetrics is a bool");

    let mut config = before.clone();
    config["ServerName"] = json!("Saved Name");
    config["EnableMetrics"] = json!(!metrics);
    server.save_configuration(&auth, config).await;

    let after = server.configuration(&auth).await;
    assert_eq!(after["ServerName"], json!("Saved Name"));
    assert_eq!(after["EnableMetrics"], json!(!metrics));
    assert_eq!(after["IsStartupWizardCompleted"], json!(true));
    assert_eq!(
        server
            .call(Method::GET, "/System/Info/Public", None, None)
            .await
            .1["ServerName"],
        json!("Saved Name")
    );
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
    let (status, login) = server
        .call(
            Method::POST,
            "/Users/AuthenticateByName",
            None,
            Some(json!({"Username": "admin", "Pw": ""})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{login}");
    let auth = format!(
        "{CLIENT}, Token=\"{}\"",
        login["AccessToken"].as_str().expect("token")
    );
    let mut config = server.configuration(&auth).await;
    assert_eq!(config["IsStartupWizardCompleted"], json!(false));
    config["ServerName"] = json!("Admin Saved");
    server.save_configuration(&auth, config).await;
    let after = server.configuration(&auth).await;
    assert_eq!(after["ServerName"], json!("Admin Saved"));
    assert_eq!(after["IsStartupWizardCompleted"], json!(false));
    assert_eq!(server.public_flag().await, json!(false));
}

// ---- Attacks on the flag after the setup is done -------------------------

impl Server {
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

    /// Waits for the new lifetime after `POST /System/Restart`.
    async fn restart(&self, auth: &str) {
        let (status, _) = self
            .call(Method::POST, "/System/Restart", Some(auth), None)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let deadline = std::time::Instant::now() + boot::STARTUP_DEADLINE;
        loop {
            assert!(std::time::Instant::now() < deadline, "no new lifetime");
            if let Ok(response) = self
                .client
                .get(format!("{}/System/Info", self.base))
                .header("Authorization", auth)
                .send()
                .await
                && response.status() == StatusCode::OK
                && let Ok(info) = response.json::<Value>().await
                && info["IsShuttingDown"] == false
                && info["HasPendingRestart"] == false
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Field-name variants, duplicate keys and wrong value types in a saved body
/// never clear the flag, whatever status the save answers.
#[tokio::test(flavor = "multi_thread")]
async fn odd_flag_values_in_a_configuration_save_never_clear_it() {
    let (server, auth) = Server::completed().await;
    let with_flag = server.open_configuration_text(&auth, true).await;
    let bodies = [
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
    ];
    for tail in bodies {
        let status = server
            .post_raw("/System/Configuration", &auth, format!("{with_flag}{tail}"))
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
}

/// Named configurations, with the flag false or with an empty body, leave the
/// flag alone (whatever status an unknown name answers).
#[tokio::test(flavor = "multi_thread")]
async fn named_configuration_saves_never_clear_the_flag() {
    let (server, auth) = Server::completed().await;
    for key in [
        "network",
        "branding",
        "encoding",
        "xbmcmetadata",
        "metadata",
        "system",
        "server",
        "NETWORK",
        "Branding",
        "ServerConfiguration",
        "Startup",
        "wizard",
    ] {
        for body in [r#"{"IsStartupWizardCompleted":false}"#, "{}", "null"] {
            server
                .post_raw(
                    &format!("/System/Configuration/{key}"),
                    &auth,
                    body.to_owned(),
                )
                .await;
            server
                .assert_setup_is_closed(&auth, &format!("after POST {key} {body}"))
                .await;
        }
    }
}

/// After completion the wizard's routes refuse a configuration body that
/// carries the flag, and the flag is untouched.
#[tokio::test(flavor = "multi_thread")]
async fn the_wizard_routes_cannot_clear_the_flag_after_completion() {
    let (server, auth) = Server::completed().await;
    let body = json!({"ServerName": "Pwned", "IsStartupWizardCompleted": false});
    assert_eq!(
        server
            .anon(Method::POST, "/Startup/Configuration", Some(body.clone()))
            .await,
        StatusCode::UNAUTHORIZED
    );
    // An authenticated administrator on the wizard route is not a way back in.
    let (status, _) = server
        .call(
            Method::POST,
            "/Startup/Configuration",
            Some(&auth),
            Some(body),
        )
        .await;
    assert!(!status.is_server_error(), "{status}");
    server
        .assert_setup_is_closed(&auth, "after /Startup/Configuration")
        .await;
}

/// A setup-completed install saved by many concurrent saves stays completed.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_saves_without_the_flag_keep_it() {
    let (server, auth) = Server::completed().await;
    let omitted = server.open_configuration_text(&auth, true).await + "}";
    let false_body =
        server.open_configuration_text(&auth, true).await + r#","IsStartupWizardCompleted":false}"#;
    let saves = (0..24).map(|i| {
        let body = if i % 2 == 0 {
            omitted.clone()
        } else {
            false_body.clone()
        };
        server.post_raw("/System/Configuration", &auth, body)
    });
    for status in futures_util::future::join_all(saves).await {
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    server
        .assert_setup_is_closed(&auth, "after 24 concurrent saves")
        .await;
}

/// A configuration save racing `POST /Startup/Complete` on a fresh install
/// cannot leave it open once Complete has answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_racing_complete_cannot_leave_setup_open() {
    for round in 0..10 {
        let server = Server::boot().await;
        let (status, login) = server
            .call(
                Method::POST,
                "/Users/AuthenticateByName",
                None,
                Some(json!({"Username": "admin", "Pw": ""})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{login}");
        let auth = format!(
            "{CLIENT}, Token=\"{}\"",
            login["AccessToken"].as_str().expect("token")
        );
        let omitted = server.open_configuration_text(&auth, true).await + "}";
        let false_body = server.open_configuration_text(&auth, false).await + "}";
        let complete = server.call(Method::POST, "/Startup/Complete", None, None);
        let saves = (0..24).map(|i| {
            let body = if i % 2 == 0 {
                omitted.clone()
            } else {
                false_body.clone()
            };
            server.post_raw("/System/Configuration", &auth, body)
        });
        let (done, _) = tokio::join!(complete, futures_util::future::join_all(saves));
        assert_eq!(done.0, StatusCode::NO_CONTENT, "round {round}: Complete");
        assert_eq!(
            server.public_flag().await,
            json!(true),
            "round {round}: Complete answered but a racing save left setup open"
        );
        assert_eq!(
            server
                .anon(Method::GET, "/Startup/Configuration", None)
                .await,
            StatusCode::UNAUTHORIZED,
            "round {round}: the setup window is open after Complete"
        );
    }
}

/// The flag set by the wizard survives the attempts to clear it and a restart.
#[tokio::test(flavor = "multi_thread")]
async fn the_flag_survives_clearing_attempts_and_a_restart() {
    let (server, auth) = Server::completed().await;
    let omitted = server.open_configuration_text(&auth, true).await + "}";
    for _ in 0..3 {
        server
            .save_configuration(&auth, serde_json::from_str(&omitted).expect("json"))
            .await;
    }
    let mut config = server.configuration(&auth).await;
    config["IsStartupWizardCompleted"] = json!(false);
    server.save_configuration(&auth, config).await;

    server.restart(&auth).await;
    server
        .assert_setup_is_closed(&auth, "after the attempts and a restart")
        .await;
}

/// A non-administrator's save is refused and changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_administrator_cannot_touch_the_configuration() {
    let (server, auth) = Server::completed().await;
    let (status, _) = server
        .call(
            Method::POST,
            "/Users/New",
            Some(&auth),
            Some(json!({"Name": "plain", "Password": "plain-pw"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, login) = server
        .call(
            Method::POST,
            "/Users/AuthenticateByName",
            None,
            Some(json!({"Username": "plain", "Pw": "plain-pw"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{login}");
    let plain = format!(
        "{CLIENT}, Token=\"{}\"",
        login["AccessToken"].as_str().expect("token")
    );
    let (status, _) = server
        .call(
            Method::POST,
            "/System/Configuration",
            Some(&plain),
            Some(json!({"ServerName": "Plain Wrote This"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    server
        .assert_setup_is_closed(&auth, "after a plain save")
        .await;
}

/// After a save racing Complete, a named-configuration save and a restart
/// still leave the install completed.
#[tokio::test(flavor = "multi_thread")]
async fn a_race_then_a_named_save_and_a_restart_keep_setup_closed() {
    for round in 0..6 {
        let server = Server::boot().await;
        let (status, login) = server
            .call(
                Method::POST,
                "/Users/AuthenticateByName",
                None,
                Some(json!({"Username": "admin", "Pw": ""})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{login}");
        let auth = format!(
            "{CLIENT}, Token=\"{}\"",
            login["AccessToken"].as_str().expect("token")
        );
        let omitted = server.open_configuration_text(&auth, true).await + "}";
        let false_body = server.open_configuration_text(&auth, false).await + "}";
        let named = server.post_raw(
            "/System/Configuration/network",
            &auth,
            r#"{"IsStartupWizardCompleted":false}"#.to_owned(),
        );
        let complete = server.call(Method::POST, "/Startup/Complete", None, None);
        let saves = (0..32).map(|i| {
            let body = if i % 2 == 0 {
                omitted.clone()
            } else {
                false_body.clone()
            };
            server.post_raw("/System/Configuration", &auth, body)
        });
        let (done, _, _) = tokio::join!(complete, futures_util::future::join_all(saves), named);
        assert_eq!(done.0, StatusCode::NO_CONTENT, "round {round}: Complete");
        assert_eq!(
            server.public_flag().await,
            json!(true),
            "round {round}: Complete answered but a racing save left setup open"
        );
        server
            .post_raw("/System/Configuration/network", &auth, "{}".to_owned())
            .await;
        server
            .assert_setup_is_closed(&auth, &format!("round {round} after a named save"))
            .await;
        if round == 5 {
            server.restart(&auth).await;
            server
                .assert_setup_is_closed(&auth, "after the race and a restart")
                .await;
        }
    }
}

/// A data dir that already has an administrator with a password is marked
/// set up at boot, with no wizard run, and stays so after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn boot_marks_an_install_with_a_password_administrator_as_set_up() {
    const PASSWORD: &str = "seeded-admin-pw";
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("client");
    let (thread, base, _) = boot::spawn_server(&client, |port| Config {
        port,
        admin_user: "admin".to_owned(),
        admin_password: PASSWORD.to_owned(),
        ..Config::test_stub(tmp.path())
    })
    .await;
    let server = Server {
        client,
        base,
        media: tmp.path().join("movies"),
        _tmp: tmp,
        _thread: thread,
    };
    let (status, login) = server
        .call(
            Method::POST,
            "/Users/AuthenticateByName",
            None,
            Some(json!({"Username": "admin", "Pw": PASSWORD})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{login}");
    let auth = format!(
        "{CLIENT}, Token=\"{}\"",
        login["AccessToken"].as_str().expect("token")
    );
    server.assert_setup_is_closed(&auth, "on first boot").await;
    server.restart(&auth).await;
    server
        .assert_setup_is_closed(&auth, "after a restart")
        .await;
}
