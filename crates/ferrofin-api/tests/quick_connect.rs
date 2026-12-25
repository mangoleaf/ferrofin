//! Quick Connect — pairing enable/initiate/connect + authorize guard.
//!
//! Drives the QuickConnect handlers through `create_router` with injected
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
    FakeSimilarItems, FakeSystem, FakeUserData, FakeUserViews, FixedAuth, fake_user_entity,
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
use ferrofin_traits::net::AuthService;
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

/// An [`AuthService`] authenticating as the admin user (so `RequireAuth` passes).
fn admin_auth() -> FixedAuth {
    FixedAuth::signed_in(user_entity(ADMIN_ID, "admin", Some("hash")))
}

/// An [`AuthService`] authenticating as `bob`, an ordinary (non-administrator)
/// account — the caller that must be refused another user's id.
fn bob_auth() -> FixedAuth {
    FixedAuth::signed_in(user_entity(BOB_ID, "bob", None))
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
    /// Makes `get_user_dto` fail, as a database read error does.
    unreadable: bool,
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
        Ok(Some(user_entity(BOB_ID, "bob", None)))
    }
    async fn get_user_by_name(&self, name: &str) -> Result<Option<UserEntity>, ServiceError> {
        Ok(mem_users().into_iter().find(|u| u.username == name))
    }
    async fn rename_user(
        &self,
        _user_id: Uuid,
        _old_name: &str,
        _new_name: &str,
    ) -> Result<(), ServiceError> {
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
        if self.unreadable {
            return Err(ServiceError::backend("disk"));
        }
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
#[derive(Default)]
struct OkQuickConnect {
    /// The user id the last `authorize_request` was made for.
    authorized_for: Mutex<Option<Uuid>>,
    /// The stored session's user, when not the admin.
    session_user: Option<Uuid>,
}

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
        match secret {
            "expired" => return Err(ServiceError::not_found("unable to find request")),
            "off" => return Err(ServiceError::unauthorized("quick connect is not active")),
            _ => {}
        }
        Ok(QuickConnectResult {
            secret: secret.into(),
            authenticated: true,
            ..QuickConnectResult::default()
        })
    }
    async fn authorize_request(&self, user_id: Uuid, _code: &str) -> Result<bool, ServiceError> {
        *self.authorized_for.lock().unwrap() = Some(user_id);
        Ok(true)
    }
    async fn get_authorized_request(
        &self,
        _secret: &str,
    ) -> Result<AuthenticationResultData, ServiceError> {
        // The authorize-time snapshot, answered only when `User` cannot be
        // built at the exchange.
        Ok(AuthenticationResultData {
            user: UserDto {
                id: self.session_user.unwrap_or(ADMIN_ID),
                name: Some("stale".to_owned()),
                ..UserDto::default()
            },
            session: SessionInfoDto {
                user_id: self.session_user.unwrap_or(ADMIN_ID),
                user_name: Some("admin".to_owned()),
                server_id: Some("server-1".to_owned()),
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
fn state(users: Arc<MemUsers>, config: Arc<MemConfig>) -> AppState {
    state_full(
        users,
        config,
        Arc::new(admin_auth()),
        Arc::new(OkQuickConnect::default()),
    )
}

/// [`state`], but with the caller's identity and the Quick Connect fake chosen
/// by the test — the cross-user authorization cases need a non-administrator
/// caller and need to read back which user the request was authorized for.
fn state_full(
    users: Arc<MemUsers>,
    config: Arc<MemConfig>,
    auth: Arc<dyn AuthService>,
    quick_connect: Arc<OkQuickConnect>,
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
        quick_connect,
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
async fn quick_connect_enabled_and_initiate_and_connect() {
    let router = create_router(state(
        Arc::new(MemUsers::default()),
        Arc::new(MemConfig::new(true)),
    ));

    let enabled = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/QuickConnect/Enabled")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(enabled.status(), StatusCode::OK);
    assert_eq!(body_json(enabled).await, serde_json::json!(true));

    let initiate = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/QuickConnect/Initiate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(initiate.status(), StatusCode::OK);
    assert_eq!(body_json(initiate).await["Code"], "123456");

    let connect = router
        .oneshot(
            Request::builder()
                .uri("/QuickConnect/Connect?secret=abc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(connect.status(), StatusCode::OK);
    let json = body_json(connect).await;
    assert_eq!(json["Secret"], "abc");
    assert_eq!(json["Authenticated"], true);
}

/// `GetQuickConnectState` catches both failures and words its own answer.
#[tokio::test]
async fn quick_connect_state_refuses_with_its_own_message() {
    for (secret, status, message) in [
        ("expired", StatusCode::NOT_FOUND, "Unknown secret"),
        ("off", StatusCode::UNAUTHORIZED, "Quick connect is disabled"),
    ] {
        let response = create_router(state(
            Arc::new(MemUsers::default()),
            Arc::new(MemConfig::new(true)),
        ))
        .oneshot(
            Request::builder()
                .uri(format!("/QuickConnect/Connect?secret={secret}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), status, "{secret}");
        assert_eq!(body_json(response).await, message);
    }
}

#[tokio::test]
async fn quick_connect_authorize_requires_auth() {
    let router = create_router(state(
        Arc::new(MemUsers::default()),
        Arc::new(MemConfig::new(true)),
    ));
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/QuickConnect/Authorize?code=123456")
                .header("X-Emby-Token", "t")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, serde_json::json!(true));
}

/// C# `QuickConnectController.AuthorizeQuickConnect` runs
/// `RequestHelpers.GetUserId(User, userId)`: a non-administrator naming another
/// user's id is refused.
///
/// This one is a privilege escalation, not just a parity divergence —
/// authorizing a pending request mints a session for the **named** user on the
/// pairing device, so an ungated `userId` let `bob` hand a device an admin
/// session.
#[tokio::test]
async fn quick_connect_authorize_cross_user_as_non_admin_is_forbidden() {
    let qc = Arc::new(OkQuickConnect::default());
    let router = create_router(state_full(
        Arc::new(MemUsers::default()),
        Arc::new(MemConfig::new(true)),
        Arc::new(bob_auth()),
        qc.clone(),
    ));
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/QuickConnect/Authorize?code=123456&userId={ADMIN_ID}"
                ))
                .header("X-Emby-Token", "t")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    // The refusal is before the manager: no session was minted for anyone.
    assert!(qc.authorized_for.lock().unwrap().is_none());
}

/// The administrator half of the same rule still works — an admin authorizing on
/// behalf of another user is served, and the request is authorized for *that*
/// user.
#[tokio::test]
async fn quick_connect_authorize_cross_user_as_admin_is_allowed() {
    let qc = Arc::new(OkQuickConnect::default());
    let router = create_router(state_full(
        Arc::new(MemUsers::default()),
        Arc::new(MemConfig::new(true)),
        Arc::new(admin_auth()),
        qc.clone(),
    ));
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/QuickConnect/Authorize?code=123456&userId={BOB_ID}"
                ))
                .header("X-Emby-Token", "t")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(*qc.authorized_for.lock().unwrap(), Some(BOB_ID));
}

/// A non-administrator naming their **own** id is served, as is omitting the
/// parameter entirely.
#[tokio::test]
async fn quick_connect_authorize_self_as_non_admin_is_allowed() {
    let qc = Arc::new(OkQuickConnect::default());
    let router = create_router(state_full(
        Arc::new(MemUsers::default()),
        Arc::new(MemConfig::new(true)),
        Arc::new(bob_auth()),
        qc.clone(),
    ));
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/QuickConnect/Authorize?code=123456&userId={BOB_ID}"
                ))
                .header("X-Emby-Token", "t")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(*qc.authorized_for.lock().unwrap(), Some(BOB_ID));
}

/// C# `UserController.AuthenticateWithQuickConnect` returns the
/// `AuthenticationResult` that `AuthorizeRequest` stored; it never
/// authenticates again. A second login counted the authorize-time session
/// against `MaxActiveSessions` (403) and left that session's token behind.
/// (`NoopSessions::authenticate_direct` panics, so a second login fails here.)
#[tokio::test]
async fn authenticate_with_quick_connect_returns_the_authorized_session() {
    let router = create_router(state(
        Arc::new(MemUsers::default()),
        Arc::new(MemConfig::new(true)),
    ));
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Users/AuthenticateWithQuickConnect")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"Secret":"sec"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["AccessToken"], "qc-token");
    assert_eq!(body["SessionInfo"]["UserName"], "admin");
    // `User` is built at the exchange, from the user as they are now, not the
    // authorize-time snapshot upstream answers (Jellyfin bug not ported).
    assert_eq!(body["User"]["Name"], "admin");
    assert_eq!(body["User"]["Policy"]["IsAdministrator"], true);
}

/// A user deleted after their code was authorized, or whose DTO cannot be
/// read, still gets the token minted then, with the `User` snapshotted at
/// authorization: the one upstream always answers, here only when the user
/// cannot be built at the exchange.
#[rstest::rstest]
#[case::deleted(Uuid::from_u128(0xdead), false)]
#[case::unreadable(ADMIN_ID, true)]
#[tokio::test]
async fn quick_connect_exchange_that_cannot_build_the_user_answers_the_snapshot(
    #[case] session_user: Uuid,
    #[case] unreadable: bool,
) {
    let router = create_router(state_full(
        Arc::new(MemUsers {
            unreadable,
            ..MemUsers::default()
        }),
        Arc::new(MemConfig::new(true)),
        Arc::new(admin_auth()),
        Arc::new(OkQuickConnect {
            session_user: Some(session_user),
            ..OkQuickConnect::default()
        }),
    ));
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Users/AuthenticateWithQuickConnect")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"Secret":"sec"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["AccessToken"], "qc-token");
    assert_eq!(json["User"]["Id"], session_user.simple().to_string());
    assert_eq!(json["User"]["Name"], "stale");
}

/// `QuickConnectDto.Secret` is `[Required]`: a missing, `null` or blank secret
/// is a model-validation 400 keyed `Secret`, before the manager is asked (the
/// fake would accept any secret).
#[tokio::test]
async fn authenticate_with_quick_connect_requires_a_secret() {
    for body in [
        "{}",
        r#"{"Secret":null}"#,
        r#"{"Secret":""}"#,
        r#"{"Secret":"  "}"#,
    ] {
        let router = create_router(state(
            Arc::new(MemUsers::default()),
            Arc::new(MemConfig::new(true)),
        ));
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Users/AuthenticateWithQuickConnect")
                    .header("Content-Type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        let json = body_json(response).await;
        assert_eq!(
            json["errors"]["Secret"][0], "The Secret field is required.",
            "{body}"
        );
    }
}
