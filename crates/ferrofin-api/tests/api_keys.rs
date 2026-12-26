//! API keys handler tests: list, create, and revoke auth keys.
//!
//! Each test drives one real handler through `tower::ServiceExt::oneshot` with
//! stub `ferrofin-traits` impls that authenticate and return canned data. Managers
//! a given handler never touches reuse the `test_support` panic fakes, so a
//! handler that strays trips a panic.
//!
//! This file carries the shared batch-12 harness (auth stub + `state()` builder
//! wiring every manager); the Devices/ClientLog/Config stubs the harness defines
//! are exercised only by their own domain files, so they are `dead_code` here.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeAppHost, FakeClientEventLogger, FakeCollections, FakeConfig, FakeDevices, FakeDto,
    FakeLibrary, FakeLyrics, FakeMediaSegments, FakeMediaSources, FakeMusic, FakePlaylists,
    FakeQuickConnect, FakeSearch, FakeSessions, FakeSimilarItems, FakeSubtitles, FakeSystem,
    FakeTrickplay, FakeTvSeries, FakeUserData, FakeUserViews, fake_user_entity,
};
use ferrofin_db::entities::security::{DeviceEntity, DeviceOptionsEntity};
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::configuration::ServerConfiguration;
use ferrofin_model::dto::DeviceInfoDto;
use ferrofin_model::querying::QueryResult;
use ferrofin_model::security::AuthenticationInfo;
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::devices::{DeviceManager, DeviceQuery};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::ClientEventLogger;
use ferrofin_traits::net::{AuthService, AuthorizationContext, RequestContext};
use ferrofin_traits::options::AuthorizationInfo;
use ferrofin_traits::security::ApiKeyManager;
use ferrofin_traits::system::ServerApplicationPaths;
use futures_util::{SinkExt as _, StreamExt as _};
use std::sync::Arc as StdArc;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;
use uuid::Uuid;

const USER_ID: Uuid = Uuid::from_u128(0x00C1_0000);

/// A minimal authenticated user.
fn user() -> UserEntity {
    fake_user_entity(USER_ID, "bob")
}

/// An auth stub that authenticates as [`USER_ID`], carrying client/version so the
/// client-log handler can build a filename.
struct OkAuth {
    is_api_key: bool,
}

#[async_trait]
impl AuthService for OkAuth {
    async fn authenticate(
        &self,
        _request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        Ok(AuthorizationInfo {
            token: Some("tok".into()),
            client: Some("Test Client".to_owned()),
            version: Some("9.9.9".to_owned()),
            is_api_key: self.is_api_key,
            user: Some(Arc::new(user())),
            is_authenticated: true,
            ..Default::default()
        })
    }
}

#[async_trait]
impl AuthorizationContext for OkAuth {
    async fn get_authorization_info(
        &self,
        _request: &RequestContext,
    ) -> Result<AuthorizationInfo, ServiceError> {
        Ok(AuthorizationInfo {
            token: Some("tok".into()),
            user: Some(Arc::new(user())),
            // Must agree with `authenticate`: the router's auth layer inserts
            // THIS value as a request extension and `RequireAuth` prefers it,
            // so dropping `is_api_key` here silently downgrades every request
            // to a non-elevated one.
            is_api_key: self.is_api_key,
            is_authenticated: true,
            ..Default::default()
        })
    }
}

/// A [`DeviceManager`] with canned devices/options, capturing option updates.
#[derive(Default)]
struct StubDevices {
    /// Device id → info returned by `get_device`/`get_devices_for_user`.
    known: Vec<DeviceInfoDto>,
    /// Device id → options row returned by `get_device_options`.
    options: Option<DeviceOptionsEntity>,
    /// Captured `(device_id, custom_name)` update calls.
    updates: Mutex<Vec<(String, Option<String>)>>,
}

#[async_trait]
impl DeviceManager for StubDevices {
    async fn create_device(&self, _device: &DeviceEntity) -> Result<DeviceEntity, ServiceError> {
        unimplemented!()
    }
    async fn save_capabilities(
        &self,
        _device_id: &str,
        _capabilities: &ferrofin_model::session::ClientCapabilities,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_capabilities(
        &self,
        _device_id: Option<&str>,
    ) -> Result<ferrofin_model::session::ClientCapabilities, ServiceError> {
        unimplemented!()
    }
    async fn get_device(&self, id: &str) -> Result<Option<DeviceInfoDto>, ServiceError> {
        Ok(self
            .known
            .iter()
            .find(|d| d.id.as_deref() == Some(id))
            .cloned())
    }
    async fn get_devices(
        &self,
        _query: &DeviceQuery,
    ) -> Result<QueryResult<DeviceEntity>, ServiceError> {
        // No live sessions to log out — the delete handler's per-device loop is a
        // no-op (so the panic `FakeSessions.logout_device` is never reached).
        Ok(QueryResult::from_items(Vec::new()))
    }
    async fn get_devices_for_user(
        &self,
        _user_id: Option<Uuid>,
    ) -> Result<QueryResult<DeviceInfoDto>, ServiceError> {
        Ok(QueryResult::from_items(self.known.clone()))
    }
    async fn delete_device(&self, _device: &DeviceEntity) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn update_device(&self, _device: &DeviceEntity) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn can_access_device(
        &self,
        _user: &UserEntity,
        _device_id: &str,
    ) -> Result<bool, ServiceError> {
        unimplemented!()
    }
    async fn update_device_options(
        &self,
        device_id: &str,
        device_name: Option<&str>,
    ) -> Result<(), ServiceError> {
        self.updates
            .lock()
            .unwrap()
            .push((device_id.to_owned(), device_name.map(ToOwned::to_owned)));
        Ok(())
    }
    async fn get_device_options(
        &self,
        _device_id: &str,
    ) -> Result<Option<DeviceOptionsEntity>, ServiceError> {
        Ok(self.options.clone())
    }
}

/// An [`ApiKeyManager`] over an in-memory list, capturing create/delete calls.
#[derive(Default)]
struct StubApiKeys {
    keys: Mutex<Vec<AuthenticationInfo>>,
    created: Mutex<Vec<String>>,
    deleted: Mutex<Vec<String>>,
    /// Held between a delete's start and its write: it notifies the first and
    /// waits for the second.
    gate: Option<[tokio::sync::Notify; 2]>,
}

#[async_trait]
impl ApiKeyManager for StubApiKeys {
    async fn get_api_keys(&self) -> Result<Vec<AuthenticationInfo>, ServiceError> {
        Ok(self.keys.lock().unwrap().clone())
    }
    async fn create_api_key(&self, name: &str) -> Result<(), ServiceError> {
        self.created.lock().unwrap().push(name.to_owned());
        Ok(())
    }
    async fn delete_api_key(&self, access_token: &str) -> Result<(), ServiceError> {
        if let Some([started, release]) = &self.gate {
            started.notify_one();
            release.notified().await;
        }
        let deleted = Some(access_token.into());
        self.keys
            .lock()
            .unwrap()
            .retain(|key| key.access_token != deleted);
        self.deleted.lock().unwrap().push(access_token.to_owned());
        Ok(())
    }
}

/// A [`ClientEventLogger`] capturing the write call and returning a fixed name.
#[derive(Default)]
struct StubClientLog {
    calls: Mutex<Vec<(String, String, Vec<u8>)>>,
}

#[async_trait]
impl ClientEventLogger for StubClientLog {
    async fn write_document(
        &self,
        client_name: &str,
        client_version: &str,
        contents: &[u8],
    ) -> Result<String, ServiceError> {
        self.calls.lock().unwrap().push((
            client_name.to_owned(),
            client_version.to_owned(),
            contents.to_vec(),
        ));
        Ok("upload_saved.log".to_owned())
    }
}

/// A [`ServerConfigurationManager`] returning a configuration with the
/// client-log upload flag set as requested.
struct StubConfig {
    allow_upload: bool,
}

#[async_trait]
impl ServerConfigurationManager for StubConfig {
    fn application_paths(&self) -> StdArc<dyn ServerApplicationPaths> {
        unimplemented!()
    }
    async fn configuration(&self) -> Result<Arc<ServerConfiguration>, ServiceError> {
        Ok(Arc::new(ServerConfiguration {
            allow_client_log_upload: self.allow_upload,
            ..Default::default()
        }))
    }
    async fn update_configuration(
        &self,
        _configuration: &ServerConfiguration,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
    async fn get_branding(
        &self,
    ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
        unimplemented!()
    }
    async fn update_branding(
        &self,
        _branding: &ferrofin_model::branding::BrandingOptions,
    ) -> Result<(), ServiceError> {
        unimplemented!()
    }
}

/// Builds an [`AppState`] over the batch-12 managers, defaulting the rest to the
/// shared panic fakes.
#[allow(clippy::too_many_arguments)]
fn state(
    auth: Arc<OkAuth>,
    devices: Arc<dyn DeviceManager>,
    api_keys: Arc<dyn ApiKeyManager>,
    client_log: Arc<dyn ClientEventLogger>,
    config: Arc<dyn ServerConfigurationManager>,
) -> AppState {
    AppState::new(
        Arc::new(FakeLibrary),
        Arc::new(ferrofin_api::test_support::FakeUsers),
        Arc::new(FakeUserViews),
        Arc::new(FakeUserData),
        Arc::new(FakeMediaSources),
        Arc::new(FakeSessions),
        Arc::new(FakeSystem),
        Arc::new(FakeAppHost),
        config,
        Arc::new(ferrofin_api::test_support::FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(FakeDto),
        auth.clone(),
        auth,
        Arc::new(FakeQuickConnect),
        Arc::new(FakePlaylists),
        Arc::new(FakeCollections),
        Arc::new(FakeTvSeries),
        Arc::new(FakeSubtitles),
        Arc::new(FakeLyrics),
        Arc::new(FakeMediaSegments),
        Arc::new(FakeTrickplay),
        devices,
        client_log,
        api_keys,
        Arc::new(ferrofin_api::test_support::FakeLocalization),
        Arc::new(ferrofin_api::test_support::FakeDisplayPreferences),
        Arc::new(ferrofin_api::test_support::FakeActivity),
        Arc::new(ferrofin_api::test_support::FakeFileSystem),
        Arc::new(ferrofin_api::test_support::FakeTasks),
    )
}

/// A device info DTO with the given id.
fn device(id: &str) -> DeviceInfoDto {
    DeviceInfoDto {
        id: Some(id.to_owned()),
        name: Some("Phone".to_owned()),
        ..Default::default()
    }
}

/// Sends an authenticated request and returns `(status, body-bytes)`.
async fn call(app: AppState, method: &str, uri: &str) -> (StatusCode, Vec<u8>) {
    call_with_body(app, method, uri, Body::empty(), None).await
}

async fn call_with_body(
    app: AppState,
    method: &str,
    uri: &str,
    body: Body,
    content_type: Option<&str>,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Emby-Token", "tok");
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    let response = create_router(app)
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, bytes)
}

fn ok_auth() -> Arc<OkAuth> {
    // Every `/Auth/Keys` route is `RequiresElevation` upstream and gated with
    // `RequireAdmin` here; an API key satisfies the policy without a
    // user/policy lookup. The gate itself is pinned in
    // `apps/ferrofin-server/tests/elevation.rs`.
    Arc::new(OkAuth { is_api_key: true })
}
// ---- ApiKeys ---------------------------------------------------------------

#[tokio::test]
async fn get_keys_wraps_in_query_result() {
    let keys = Arc::new(StubApiKeys::default());
    keys.keys.lock().unwrap().push(AuthenticationInfo {
        app_name: Some("cli".to_owned()),
        access_token: Some("abc".into()),
        ..Default::default()
    });
    let app = state(
        ok_auth(),
        Arc::new(FakeDevices),
        keys,
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, body) = call(app, "GET", "/Auth/Keys").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["TotalRecordCount"], 1);
    assert_eq!(json["Items"][0]["AppName"], "cli");
    assert_eq!(json["Items"][0]["AccessToken"], "abc");
}

#[tokio::test]
async fn create_key_passes_app_name() {
    let keys = Arc::new(StubApiKeys::default());
    let captured = keys.clone();
    let app = state(
        ok_auth(),
        Arc::new(FakeDevices),
        keys,
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, _) = call(app.clone(), "POST", "/Auth/Keys?app=my-app").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // The string binder does not trim: a padded name is stored as sent.
    let (status, _) = call(app, "POST", "/Auth/Keys?app=%20padded%20").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        captured.created.lock().unwrap().as_slice(),
        &["my-app", " padded "]
    );
}

/// `[FromQuery, Required] string app`: absent, empty or nothing but white
/// space is a 400 before the action runs (a live Jellyfin 12.4 answers "The
/// app field is required." for all three), and no key is created.
#[tokio::test]
async fn create_key_missing_or_blank_app_is_bad_request() {
    let keys = Arc::new(StubApiKeys::default());
    let captured = keys.clone();
    let app = state(
        ok_auth(),
        Arc::new(FakeDevices),
        keys,
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    for uri in ["/Auth/Keys", "/Auth/Keys?app=", "/Auth/Keys?app=%20"] {
        let (status, _) = call(app.clone(), "POST", uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
    }
    assert!(captured.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn revoke_key_passes_token() {
    let keys = Arc::new(StubApiKeys::default());
    let captured = keys.clone();
    let app = state(
        ok_auth(),
        Arc::new(FakeDevices),
        keys,
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, _) = call(app, "DELETE", "/Auth/Keys/tok-123").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(captured.deleted.lock().unwrap().as_slice(), &["tok-123"]);
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Serves a server with `keys` and opens a socket on it with the key `tok`
/// ([`OkAuth`]'s).
async fn socket_with_key(keys: &Arc<StubApiKeys>) -> (AppState, Socket) {
    let app = state(
        ok_auth(),
        Arc::new(FakeDevices),
        Arc::clone(keys) as Arc<dyn ApiKeyManager>,
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/socket", listener.local_addr().unwrap());
    let router = create_router(app.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let (socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("upgrade");
    (app, socket)
}

/// The next frame, failing after 10 s instead of hanging.
async fn next_frame(socket: &mut Socket) -> Message {
    let frame = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next());
    let frame = frame.await.expect("a frame in time");
    frame.expect("an open socket").expect("a frame")
}

/// A key deleted between the upgrade's authentication and the socket's start
/// is noticed, and the socket closed before it is served.
#[tokio::test]
async fn a_key_deleted_during_the_upgrade_closes_its_socket() {
    let (_, mut socket) = socket_with_key(&Arc::default()).await;
    let first = next_frame(&mut socket).await;
    assert!(matches!(first, Message::Close(Some(_))), "{first:?}");
}

/// `RevokeKey` never reads `RequestAborted`: an administrator's client that
/// hangs up mid-delete leaves neither the key nor a socket opened with it.
#[tokio::test]
async fn a_client_that_hangs_up_still_deletes_the_key_and_closes_its_socket() {
    let keys = Arc::new(StubApiKeys {
        keys: Mutex::new(vec![AuthenticationInfo {
            access_token: Some("tok".into()),
            ..Default::default()
        }]),
        gate: Some(Default::default()),
        ..Default::default()
    });
    let (app, mut socket) = socket_with_key(&keys).await;
    let keep_alive = Message::text(r#"{"MessageType":"KeepAlive"}"#);
    socket.send(keep_alive).await.expect("send");
    let ack = next_frame(&mut socket).await;
    assert!(ack.is_text(), "the socket is served: {ack:?}");

    let request = tokio::spawn(async { call(app, "DELETE", "/Auth/Keys/tok").await });
    let [started, release] = keys.gate.as_ref().unwrap();
    started.notified().await;
    // The client hangs up: the request's future is dropped mid-delete.
    request.abort();
    assert!(request.await.is_err_and(|e| e.is_cancelled()));
    release.notify_one();
    let end = next_frame(&mut socket).await;
    assert!(matches!(end, Message::Close(Some(_))), "{end:?}");
    assert!(keys.keys.lock().unwrap().is_empty());
}
