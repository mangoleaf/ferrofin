//! Startup wizard — server configuration round-trip + first-user password.
//!
//! Drives the Startup handlers through `create_router` with injected
//! `ferrofin-traits` fakes that authenticate and return canned data, asserting the
//! status and wire-body shape. (Harness copied from the batch6 handler tests.)

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeAuthContext, FakeDto, FakeLibrary, FakeMediaSources, FakeMusic, FakeProviders, FakeSearch,
    FakeSimilarItems, FakeSystem, FakeUserData, FakeUserViews, FixedAuth, RacedConfig,
    fake_user_entity,
};
use ferrofin_db::entities::security::DeviceEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::configuration::{ServerConfiguration, UserConfiguration};
use ferrofin_model::dto::{NameIdPair, SessionInfoDto, UserDto};
use ferrofin_model::quick_connect::QuickConnectResult;
use ferrofin_model::session::{
    ClientCapabilities, GeneralCommand, MessageCommand, PlayRequest, PlaybackProgressInfo,
    PlaybackStartInfo, PlaybackStopInfo, PlaystateRequest, SessionMessageType, TranscodingInfo,
};
use ferrofin_model::users::UserPolicy;
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::UserManager;
use ferrofin_traits::options::AuthorizationInfo;
use ferrofin_traits::security::QuickConnect;
use ferrofin_traits::session::{AuthenticationRequest, AuthenticationResultData, SessionManager};
use ferrofin_traits::system::ServerApplicationPaths;
use std::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_ID: Uuid = Uuid::from_u128(0x0AD1);
const BOB_ID: Uuid = Uuid::from_u128(0x0B0B);

/// Builds a neutral [`UserEntity`] with the given id + name (no `Default`).
fn user_entity(id: Uuid, username: &str, password: Option<&str>) -> UserEntity {
    UserEntity {
        password: password.map(ToOwned::to_owned),
        ..fake_user_entity(id, username)
    }
}

/// An `AuthService` authenticating as the admin user (so `RequireAuth` passes).
fn admin_auth() -> FixedAuth {
    FixedAuth::signed_in(user_entity(ADMIN_ID, "admin", Some("hash")))
}

/// A [`UserManager`] backed by an in-memory table, recording password/policy
/// writes so the tests can assert them.
#[derive(Default)]
struct MemUsers {
    /// Records the last (user_id, new_password) passed to `change_password`.
    changed_password: Mutex<Option<(Uuid, String)>>,
    /// Records the last policy passed to `update_policy`.
    updated_policy: Mutex<Option<(Uuid, UserPolicy)>>,
    /// Records whether `delete_user` was called and for whom.
    deleted: Mutex<Option<Uuid>>,
    /// The `Password` column the seeded first user reports. `None` (the default)
    /// is a freshly bootstrapped admin: `insert_user` omits the column, so it is
    /// SQL NULL, which is what makes the wizard's first write legal.
    first_user_password: Option<String>,
    /// When set, `get_first_user` reports that there is no first user at all.
    no_first_user: bool,
    /// The seeded first user's name; `bob` when unset.
    first_user_name: Option<String>,
    /// Records the last new name passed to `rename_user`.
    renamed: Mutex<Option<String>>,
}

/// The fixed two-user table shared by [`MemUsers`] and the assertions.
fn mem_users() -> Vec<UserEntity> {
    vec![
        user_entity(ADMIN_ID, "admin", Some("hash")),
        user_entity(BOB_ID, "bob", None),
    ]
}

#[async_trait]
impl UserManager for MemUsers {
    async fn get_users(&self) -> Result<Vec<UserEntity>, ServiceError> {
        Ok(mem_users())
    }
    async fn initialize(&self) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        Ok(mem_users().into_iter().find(|u| u.id == id.to_string()))
    }
    async fn get_first_user(&self) -> Result<Option<UserEntity>, ServiceError> {
        if self.no_first_user {
            return Ok(None);
        }
        Ok(Some(user_entity(
            BOB_ID,
            self.first_user_name.as_deref().unwrap_or("bob"),
            self.first_user_password.as_deref(),
        )))
    }
    async fn get_user_by_name(&self, name: &str) -> Result<Option<UserEntity>, ServiceError> {
        Ok(mem_users().into_iter().find(|u| u.username == name))
    }
    async fn rename_user(
        &self,
        _user_id: Uuid,
        _old_name: &str,
        new_name: &str,
    ) -> Result<(), ServiceError> {
        *self.renamed.lock().unwrap() = Some(new_name.to_owned());
        Ok(())
    }
    async fn update_user(&self, _user: &UserEntity) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn create_user(&self, name: &str) -> Result<UserEntity, ServiceError> {
        Ok(user_entity(Uuid::from_u128(0x0E11), name, None))
    }
    async fn delete_user(&self, user_id: Uuid) -> Result<(), ServiceError> {
        *self.deleted.lock().unwrap() = Some(user_id);
        Ok(())
    }
    async fn reset_password(&self, _user_id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn change_password(&self, user_id: Uuid, new_password: &str) -> Result<(), ServiceError> {
        *self.changed_password.lock().unwrap() = Some((user_id, new_password.to_owned()));
        Ok(())
    }
    async fn authenticate_user(
        &self,
        _username: &str,
        _password: &str,
        _remote_endpoint: &str,
        _is_user_session: bool,
    ) -> Result<Option<UserEntity>, ServiceError> {
        Ok(Some(user_entity(ADMIN_ID, "admin", Some("hash"))))
    }
    async fn ensure_sign_in_allowed(
        &self,
        _user: &UserEntity,
        _remote_endpoint: &str,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_authentication_providers(&self) -> Result<Vec<NameIdPair>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_password_reset_providers(&self) -> Result<Vec<NameIdPair>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_user_dto(
        &self,
        user: &UserEntity,
        server_id: Option<String>,
    ) -> Result<UserDto, ServiceError> {
        // The admin user reports IsAdministrator; everyone else does not.
        let is_admin = user.id == ADMIN_ID.to_string();
        Ok(UserDto {
            id: Uuid::parse_str(&user.id).unwrap_or_else(|_| Uuid::nil()),
            name: Some(user.username.clone()),
            server_id,
            policy: Some(UserPolicy {
                is_administrator: is_admin,
                ..UserPolicy::default()
            }),
            configuration: Some(UserConfiguration::default()),
            ..UserDto::default()
        })
    }
    async fn update_configuration(
        &self,
        _user_id: Uuid,
        _config: &UserConfiguration,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn update_policy(&self, user_id: Uuid, policy: &UserPolicy) -> Result<(), ServiceError> {
        *self.updated_policy.lock().unwrap() = Some((user_id, policy.clone()));
        Ok(())
    }
    async fn clear_profile_image(&self, _user: &UserEntity) -> Result<(), ServiceError> {
        Ok(())
    }
}

/// A [`ServerConfigurationManager`] over an in-memory [`ServerConfiguration`],
/// recording the last persisted value.
struct MemConfig {
    /// The current configuration, mutated by `update_configuration`.
    config: Mutex<ServerConfiguration>,
}

impl MemConfig {
    fn new(wizard_done: bool) -> Self {
        let c = ServerConfiguration {
            is_startup_wizard_completed: wizard_done,
            server_name: "Old".to_owned(),
            ..ServerConfiguration::default()
        };
        Self {
            config: Mutex::new(c),
        }
    }
}

#[async_trait]
impl ServerConfigurationManager for MemConfig {
    fn application_paths(&self) -> Arc<dyn ServerApplicationPaths> {
        Arc::new(ferrofin_api::test_support::FakePaths)
    }
    async fn configuration(&self) -> Result<Arc<ServerConfiguration>, ServiceError> {
        Ok(Arc::new(self.config.lock().unwrap().clone()))
    }
    async fn update_configuration(
        &self,
        configuration: &ServerConfiguration,
    ) -> Result<(), ServiceError> {
        *self.config.lock().unwrap() = configuration.clone();
        Ok(())
    }
    async fn get_branding(
        &self,
    ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
        Ok(ferrofin_model::branding::BrandingOptions::default())
    }
    async fn update_branding(
        &self,
        _branding: &ferrofin_model::branding::BrandingOptions,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
}

/// A [`QuickConnect`] returning canned pairing data.
struct OkQuickConnect;

#[async_trait]
impl QuickConnect for OkQuickConnect {
    async fn is_enabled(&self) -> Result<bool, ServiceError> {
        Ok(true)
    }
    async fn try_connect(
        &self,
        _authorization_info: &AuthorizationInfo,
    ) -> Result<QuickConnectResult, ServiceError> {
        Ok(QuickConnectResult {
            secret: "sec".into(),
            code: "123456".to_owned(),
            ..QuickConnectResult::default()
        })
    }
    async fn check_request_status(&self, secret: &str) -> Result<QuickConnectResult, ServiceError> {
        Ok(QuickConnectResult {
            secret: secret.into(),
            authenticated: true,
            ..QuickConnectResult::default()
        })
    }
    async fn authorize_request(&self, _user_id: Uuid, _code: &str) -> Result<bool, ServiceError> {
        Ok(true)
    }
    async fn get_authorized_request(
        &self,
        _secret: &str,
    ) -> Result<AuthenticationResultData, ServiceError> {
        Ok(AuthenticationResultData {
            user: UserDto::default(),
            session: SessionInfoDto {
                user_id: ADMIN_ID,
                user_name: Some("admin".to_owned()),
                ..SessionInfoDto::default()
            },
            access_token: "qc-token".into(),
        })
    }
}

/// A [`SessionManager`] whose `revoke_user_tokens` no-ops (used by delete/policy);
/// every other method is unused by these tests.
struct NoopSessions;

#[async_trait]
impl SessionManager for NoopSessions {
    async fn log_session_activity(
        &self,
        _app_name: &str,
        _app_version: &str,
        _device_id: &str,
        _device_name: &str,
        _remote_endpoint: &str,
        _user: Option<&UserEntity>,
    ) -> Result<SessionInfoDto, ServiceError> {
        unimplemented!("fake")
    }
    async fn on_playback_start(&self, _info: &PlaybackStartInfo) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn on_playback_progress(
        &self,
        _info: &PlaybackProgressInfo,
        _is_automated: bool,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn on_playback_stopped(&self, _info: &PlaybackStopInfo) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn report_session_ended(&self, _session_id: &str) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn send_general_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &GeneralCommand,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn send_message_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &MessageCommand,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn send_play_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &PlayRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn send_playstate_command(
        &self,
        _controlling_session_id: &str,
        _session_id: &str,
        _command: &PlaystateRequest,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn send_message_to_admin_sessions(
        &self,
        _message_type: SessionMessageType,
        _data: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn send_message_to_user_sessions(
        &self,
        _user_ids: &[Uuid],
        _message_type: SessionMessageType,
        _data: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn send_restart_required_notification(&self) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn add_additional_user(
        &self,
        _session_id: &str,
        _user_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn remove_additional_user(
        &self,
        _session_id: &str,
        _user_id: Uuid,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn report_now_viewing_item(
        &self,
        _session_id: &str,
        _item_id: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn authenticate_new_session(
        &self,
        _request: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        unimplemented!("fake")
    }
    async fn authenticate_direct(
        &self,
        _request: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        unimplemented!("fake")
    }
    async fn report_capabilities(
        &self,
        _session_id: &str,
        _capabilities: &ClientCapabilities,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn report_transcoding_info(
        &self,
        _device_id: &str,
        _info: &TranscodingInfo,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn clear_transcoding_info(&self, _device_id: &str) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn get_sessions(
        &self,
        _user_id: Uuid,
        _device_id: Option<&str>,
        _active_within_seconds: Option<i32>,
        _controllable_user_to_check: Option<Uuid>,
        _is_api_key: bool,
    ) -> Result<Vec<SessionInfoDto>, ServiceError> {
        unimplemented!("fake")
    }
    async fn get_session_by_authentication_token(
        &self,
        _token: &str,
        _device_id: &str,
        _remote_endpoint: &str,
    ) -> Result<SessionInfoDto, ServiceError> {
        unimplemented!("fake")
    }
    async fn logout(&self, _access_token: &str) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn logout_device(&self, _device: &DeviceEntity) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
    async fn revoke_user_tokens(
        &self,
        _user_id: Uuid,
        _current_access_token: &str,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn close_live_stream_if_needed(
        &self,
        _live_stream_id: &str,
        _session_or_play_session_id: &str,
    ) -> Result<(), ServiceError> {
        unimplemented!("fake")
    }
}

/// Assembles an [`AppState`] from the batch-6 fakes plus panic fakes elsewhere.
fn state(users: Arc<MemUsers>, config: Arc<impl ServerConfigurationManager + 'static>) -> AppState {
    state_with_auth(users, config, Arc::new(admin_auth()))
}

/// `state`, with the auth service chosen by the caller — the anonymous case
/// needs one that REJECTS, since `admin_auth` authenticates every request.
fn state_with_auth(
    users: Arc<MemUsers>,
    config: Arc<impl ServerConfigurationManager + 'static>,
    auth: Arc<dyn ferrofin_traits::net::AuthService>,
) -> AppState {
    AppState::new(
        Arc::new(FakeLibrary),
        users,
        Arc::new(FakeUserViews),
        Arc::new(FakeUserData),
        Arc::new(FakeMediaSources),
        Arc::new(NoopSessions),
        Arc::new(FakeSystem),
        Arc::new(ferrofin_api::test_support::FakeAppHost),
        config,
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(FakeDto),
        Arc::new(FakeAuthContext),
        auth,
        Arc::new(OkQuickConnect),
        Arc::new(ferrofin_api::test_support::FakePlaylists),
        Arc::new(ferrofin_api::test_support::FakeCollections),
        Arc::new(ferrofin_api::test_support::FakeTvSeries),
        Arc::new(ferrofin_api::test_support::FakeSubtitles),
        Arc::new(ferrofin_api::test_support::FakeLyrics),
        Arc::new(ferrofin_api::test_support::FakeMediaSegments),
        Arc::new(ferrofin_api::test_support::FakeTrickplay),
        Arc::new(ferrofin_api::test_support::FakeDevices),
        Arc::new(ferrofin_api::test_support::FakeClientEventLogger),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(ferrofin_api::test_support::FakeLocalization),
        Arc::new(ferrofin_api::test_support::FakeDisplayPreferences),
        Arc::new(ferrofin_api::test_support::FakeActivity),
        Arc::new(ferrofin_api::test_support::FakeFileSystem),
        Arc::new(ferrofin_api::test_support::FakeTasks),
    )
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}
#[tokio::test]
async fn startup_configuration_round_trip_and_complete() {
    let config = Arc::new(MemConfig::new(false));
    let router = create_router(state(Arc::new(MemUsers::default()), config.clone()));

    // GET reflects the current server name.
    let got = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/Startup/Configuration")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(got.status(), StatusCode::OK);
    assert_eq!(body_json(got).await["ServerName"], "Old");

    // POST updates it.
    let update = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Startup/Configuration")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "ServerName": "New", "UICulture": "en-GB" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(update.status(), StatusCode::NO_CONTENT);
    assert_eq!(config.config.lock().unwrap().server_name, "New");

    // Complete flips the wizard flag.
    let complete = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Startup/Complete")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(complete.status(), StatusCode::NO_CONTENT);
    assert!(config.config.lock().unwrap().is_startup_wizard_completed);
}

/// `UpdateInitialConfiguration` assigns its four members on the live
/// configuration, so the wizard's save keeps one that lands after the handler
/// read the document; a member the body leaves out or sends as `null` is saved
/// empty (`?? string.Empty`).
#[tokio::test]
async fn the_wizards_configuration_save_keeps_one_that_raced_it() {
    let config = Arc::new(RacedConfig::default());
    let saved = create_router(state(Arc::new(MemUsers::default()), Arc::clone(&config)))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Startup/Configuration")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"ServerName":"New","UICulture":"en-GB","MetadataCountryCode":null}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::NO_CONTENT);
    let stored = config.stored();
    assert_eq!(stored.server_name, "New");
    assert_eq!(stored.ui_culture, "en-GB");
    assert_eq!(stored.metadata_country_code, "");
    assert_eq!(stored.preferred_metadata_language, "");
}

/// `UpdateInitialConfiguration` is a synchronous action: a client that hangs
/// up once its request is in does not stop the save.
#[tokio::test]
async fn the_wizards_configuration_save_finishes_for_a_client_that_hangs_up() {
    let config = Arc::new(RacedConfig::default());
    let request = create_router(state(Arc::new(MemUsers::default()), Arc::clone(&config))).oneshot(
        Request::builder()
            .method("POST")
            .uri("/Startup/Configuration")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"ServerName":"New"}"#))
            .unwrap(),
    );
    config.hang_up_at_the_save(request).await;
    assert_eq!(config.stored().server_name, "New");
}

/// C# gates the whole `StartupController` with
/// `[Authorize(Policy = Policies.FirstTimeSetupOrElevated)]`
/// (StartupController.cs:18): anonymous while the wizard is incomplete,
/// administrator-only once it is complete. Ungated, an anonymous caller could
/// rename the first administrator and set its password on a configured server.
#[tokio::test]
async fn startup_endpoints_close_once_the_wizard_is_complete() {
    let router = create_router(state_with_auth(
        Arc::new(MemUsers::default()),
        Arc::new(MemConfig::new(true)),
        // No credentials on the request — the anonymous case the policy closes.
        Arc::new(ferrofin_api::test_support::FakeAuthService),
    ));

    for (method, uri) in [
        ("GET", "/Startup/Configuration"),
        ("GET", "/Startup/User"),
        ("GET", "/Startup/FirstUser"),
        ("POST", "/Startup/Complete"),
        ("POST", "/Startup/RemoteAccess"),
    ] {
        let res = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri} must not be anonymous once setup is complete"
        );
    }
}

#[tokio::test]
async fn startup_user_get_and_set_password() {
    let users = Arc::new(MemUsers::default());
    let router = create_router(state(users.clone(), Arc::new(MemConfig::new(false))));

    let got = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/Startup/User")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(got.status(), StatusCode::OK);
    assert_eq!(body_json(got).await["Name"], "bob");

    // Setting the first user's password records the change.
    let set = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Startup/User")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "Name": "bob", "Password": "hunter2" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(set.status(), StatusCode::NO_CONTENT);
    let (id, pw) = users.changed_password.lock().unwrap().clone().unwrap();
    assert_eq!(id, BOB_ID);
    assert_eq!(pw, "hunter2");
}

// ---------------------------------------------------------------------------
// `POST /Startup/User` — the guard from upstream security commit 62a5ded920
// ("Prevent unauthenticated re-run of the startup wizard on misconfiguration",
// Shadowghost, 2026-07-17), in every Jellyfin release since v12.0. These three
// cases are transliterated from upstream's own
// `tests/Jellyfin.Api.Tests/Controllers/StartupControllerTests.cs`. Jellyfin
// 10.11.8 predates the commit and answers 204 for all of them, silently
// re-setting an already-provisioned admin's password — a Jellyfin bug, which is
// why a 10.11.8 server cannot be the oracle for this behaviour. These tests are.
//
// Do not relax any of them: 10.11.8's shape is the hole batch A1 closed on this
// same controller, one layer deeper.

/// Drives one `POST /Startup/User` against `users` and returns the response.
async fn post_startup_user_response(
    users: Arc<MemUsers>,
    body: serde_json::Value,
) -> axum::response::Response {
    let router = create_router(state(users, Arc::new(MemConfig::new(false))));
    router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Startup/User")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// Drives one `POST /Startup/User` against `users` and returns the status.
async fn post_startup_user(users: Arc<MemUsers>, body: serde_json::Value) -> StatusCode {
    post_startup_user_response(users, body).await.status()
}

/// `UpdateStartupUser` renames only when the sent name differs from the stored
/// one under `StringComparison.InvariantCultureIgnoreCase`: a change of case,
/// of any letter, keeps the stored name (and so announces no `UserUpdated`).
#[rstest::rstest]
#[case("bob", "Bob", None)]
#[case("ärne", "Ärne", None)]
#[case("ÄRNE", "ärne", None)]
#[case("ärne", "Arne", Some("Arne"))]
#[case("bob", "robert", Some("robert"))]
#[tokio::test]
async fn startup_user_post_renames_only_a_name_that_differs_beyond_case(
    #[case] stored: &str,
    #[case] sent: &str,
    #[case] renamed: Option<&str>,
) {
    let users = Arc::new(MemUsers {
        first_user_name: Some(stored.to_owned()),
        ..MemUsers::default()
    });
    let status = post_startup_user(
        users.clone(),
        serde_json::json!({ "Name": sent, "Password": "pw" }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(users.renamed.lock().unwrap().as_deref(), renamed);
    assert_eq!(
        users.changed_password.lock().unwrap().clone(),
        Some((BOB_ID, "pw".to_owned()))
    );
}

/// `startupUserDto.Name is not null`: a missing or null `Name` renames no one.
#[rstest::rstest]
#[case(serde_json::json!({ "Password": "pw" }))]
#[case(serde_json::json!({ "Name": null, "Password": "pw" }))]
#[tokio::test]
async fn startup_user_post_without_a_name_keeps_the_stored_one(#[case] body: serde_json::Value) {
    let users = Arc::new(MemUsers::default());
    assert_eq!(
        post_startup_user(users.clone(), body).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(users.renamed.lock().unwrap().as_deref(), None);
}

#[tokio::test]
async fn startup_user_post_returns_404_when_no_first_user() {
    // upstream: `var user = _userManager.GetFirstUser(); if (user is null) return NotFound();`
    // (upstream `UpdateStartupUser_WhenNoUserExists_ReturnsNotFound`).
    let users = Arc::new(MemUsers {
        no_first_user: true,
        ..MemUsers::default()
    });
    let response = post_startup_user_response(
        users.clone(),
        serde_json::json!({ "Name": "admin", "Password": "pw" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    // The parameterless `NotFound()`: ASP.NET's ProblemDetails, no message.
    let problem = body_json(response).await;
    assert_eq!(problem["title"], "Not Found");
    assert_eq!(problem["status"], 404);
    assert!(users.changed_password.lock().unwrap().is_none());
}

#[tokio::test]
async fn startup_user_post_forbidden_when_password_already_set() {
    // upstream: `if (!string.IsNullOrEmpty(user.Password)) return Forbid();`
    // Upstream's `UpdateStartupUser_WhenPasswordAlreadyConfigured_ReturnsForbidden`
    // asserts `ForbidResult` AND `ChangePassword(..) Times.Never` — the status
    // alone would not prove the write was skipped, which is the whole point of
    // the guard.
    let users = Arc::new(MemUsers {
        first_user_password: Some("already-set-hash".to_owned()),
        ..MemUsers::default()
    });
    let status = post_startup_user(
        users.clone(),
        serde_json::json!({ "Name": "attacker", "Password": "new-pw" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        users.changed_password.lock().unwrap().is_none(),
        "the wizard overwrote an already-provisioned account's password"
    );
}

#[tokio::test]
async fn startup_user_post_checks_forbid_before_the_empty_password_bad_request() {
    // Ordering matters: upstream checks NotFound -> Forbid -> BadRequest. An
    // implementation that validated the body first would leak, via a 400, that
    // the wizard is still reachable for a provisioned account.
    let provisioned = Arc::new(MemUsers {
        first_user_password: Some("already-set-hash".to_owned()),
        ..MemUsers::default()
    });
    assert_eq!(
        post_startup_user(
            provisioned,
            serde_json::json!({ "Name": "bob", "Password": "   " })
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // …and with no password yet, the same body IS the BadRequest arm
    // (`string.IsNullOrWhiteSpace(startupUserDto.Password)`).
    let virgin = Arc::new(MemUsers::default());
    assert_eq!(
        post_startup_user(
            virgin.clone(),
            serde_json::json!({ "Name": "bob", "Password": "   " })
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert!(virgin.changed_password.lock().unwrap().is_none());
}

#[tokio::test]
async fn startup_user_post_treats_an_empty_password_column_as_unset() {
    // upstream guards on `!string.IsNullOrEmpty(user.Password)`, not on "is the
    // column present". A `Password` of `''` — reachable through an adopted or
    // hand-edited Jellyfin DB, never through `DefaultAuthenticationProvider`,
    // which writes NULL — must still be able to run the wizard once.
    let users = Arc::new(MemUsers {
        first_user_password: Some(String::new()),
        ..MemUsers::default()
    });
    let status = post_startup_user(
        users.clone(),
        serde_json::json!({ "Name": "bob", "Password": "hunter2" }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (id, pw) = users.changed_password.lock().unwrap().clone().unwrap();
    assert_eq!((id, pw.as_str()), (BOB_ID, "hunter2"));
}
