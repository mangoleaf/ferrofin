//! Devices handler tests: device listing, info, options, and deletion.
//!
//! Each test drives one real handler through `tower::ServiceExt::oneshot` with
//! stub `ferrofin-traits` impls that authenticate and return canned data. Managers
//! a given handler never touches reuse the `test_support` panic fakes, so a
//! handler that strays trips a panic.
//!
//! This file carries the shared batch-12 harness (auth stub + `state()` builder
//! wiring every manager); the ApiKeys/ClientLog/Config stubs the harness defines
//! are exercised only by their own domain files, so they are `dead_code` here.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    FakeAppHost, FakeClientEventLogger, FakeCollections, FakeConfig, FakeDto, FakeLibrary,
    FakeLyrics, FakeMediaSegments, FakeMediaSources, FakeMusic, FakePlaylists, FakeQuickConnect,
    FakeSearch, FakeSessions, FakeSimilarItems, FakeSubtitles, FakeSystem, FakeTrickplay,
    FakeTvSeries, FakeUserData, FakeUserViews, fake_user_entity,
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
use std::sync::Arc as StdArc;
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
    /// A real API key has no user at all.
    userless: bool,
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
            user: (!self.userless).then(|| Arc::new(user())),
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
            user: (!self.userless).then(|| Arc::new(user())),
            // Must agree with `authenticate` above: the router's auth layer
            // inserts THIS value as a request extension and `RequireAuth`
            // prefers it, so a stub that drops `is_api_key` here silently
            // downgrades every request to a non-elevated one.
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
    /// Captured `get_devices_for_user` arguments — the id the handler *resolved*,
    /// which is what the `RequestHelpers.GetUserId` port has to get right.
    for_user: Mutex<Vec<Option<Uuid>>>,
    /// Captured `get_device` ids, in the order they were looked up.
    looked_up: Mutex<Vec<String>>,
    /// Captured `get_devices` device ids: the delete handler asks for a
    /// device's rows only to log them out.
    logging_out: Mutex<Vec<String>>,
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
        self.looked_up.lock().unwrap().push(id.to_owned());
        Ok(self
            .known
            .iter()
            .find(|d| d.id.as_deref() == Some(id))
            .cloned())
    }
    async fn get_devices(
        &self,
        query: &DeviceQuery,
    ) -> Result<QueryResult<DeviceEntity>, ServiceError> {
        self.logging_out
            .lock()
            .unwrap()
            .extend(query.device_id.clone());
        // No live sessions to log out — the delete handler's per-device loop is a
        // no-op (so the panic `FakeSessions.logout_device` is never reached).
        Ok(QueryResult::from_items(Vec::new()))
    }
    async fn get_devices_for_user(
        &self,
        user_id: Option<Uuid>,
    ) -> Result<QueryResult<DeviceInfoDto>, ServiceError> {
        self.for_user.lock().unwrap().push(user_id);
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

/// Every `DevicesController` route is `[Authorize(Policy = RequiresElevation)]`
/// upstream, and [`RequireAdmin`](ferrofin_api::auth::RequireAdmin) enforces
/// that here — so these tests authenticate as an API key, which satisfies the
/// policy without a user/policy lookup, exactly as C# does.
///
/// The non-elevated caller is covered separately by
/// `an_ordinary_user_cannot_read_devices`, which is what pins the gate itself.
fn ok_auth() -> Arc<OkAuth> {
    Arc::new(OkAuth {
        is_api_key: true,
        userless: false,
    })
}
// ---- Devices ---------------------------------------------------------------

#[tokio::test]
async fn get_devices_returns_the_users_devices() {
    let devices = Arc::new(StubDevices {
        known: vec![device("dev-1"), device("dev-2")],
        ..Default::default()
    });
    let app = state(
        ok_auth(),
        devices,
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, body) = call(app, "GET", "/Devices").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["TotalRecordCount"], 2);
    assert_eq!(json["Items"][0]["Id"], "dev-1");
}

#[tokio::test]
async fn get_devices_treats_an_all_zero_or_empty_user_id_as_absent() {
    // Half 1 of C# `RequestHelpers.GetUserId` (v10.11.8
    // `Jellyfin.Api/Helpers/RequestHelpers.cs`:73-77): `userId.IsNullOrEmpty()`
    // is true for `Guid.Empty`, so an all-zero id falls back to the caller. The
    // elevation policy on this controller neutralises only half 2, so the
    // hand-rolled `unwrap_or(caller)` here still dropped this: measured on the
    // lane-3 pair as the administrator, `?userId=<all-zero>` was `404` on
    // Ferrofin against `200` with the caller's devices on Jellyfin 10.11.8.
    //
    // The empty and whitespace-only spellings are the same case: ASP.NET binds
    // an empty value for a `Guid?` to `null`, and both were a `400` here.
    for query in [
        "",
        "?userId=00000000-0000-0000-0000-000000000000",
        "?userId=",
        "?userId=%20",
    ] {
        let devices = Arc::new(StubDevices {
            known: vec![device("dev-1")],
            ..Default::default()
        });
        let app = state(
            ok_auth(),
            devices.clone(),
            Arc::new(ferrofin_api::test_support::FakeApiKeys),
            Arc::new(FakeClientEventLogger),
            Arc::new(FakeConfig),
        );
        let (status, _) = call(app, "GET", &format!("/Devices{query}")).await;
        assert_eq!(status, StatusCode::OK, "GET /Devices{query}");
        assert_eq!(
            devices.for_user.lock().unwrap().as_slice(),
            [Some(USER_ID)],
            "GET /Devices{query} must resolve to the caller, not the literal id"
        );
    }
}

#[tokio::test]
async fn get_devices_hands_a_userless_api_key_to_the_manager_as_the_nil_id() {
    // An API key has no user: `RequestHelpers.GetUserId` yields `Guid.Empty`,
    // and `DeviceManager.GetDevicesForUser` filters on nothing for it. That
    // check lives in the manager, where upstream has it (`device_manager.rs`
    // reads the nil id as no user; `elevation.rs` `an_api_key_lists_every_device`
    // runs it end to end), so the handler passes the nil caller through, not a
    // 400 or a 404.
    let devices = Arc::new(StubDevices {
        known: vec![device("dev-1")],
        ..Default::default()
    });
    let app = state(
        Arc::new(OkAuth {
            is_api_key: true,
            userless: true,
        }),
        devices.clone(),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, _) = call(app, "GET", "/Devices").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        devices.for_user.lock().unwrap().as_slice(),
        [Some(Uuid::nil())]
    );
}

#[tokio::test]
async fn get_devices_honours_an_explicitly_named_user() {
    // The other side of the same rule: a real id is passed through untouched
    // (the caller here is an administrator — the controller's elevation policy
    // guarantees that — so half 2 admits it).
    let other = Uuid::from_u128(0x00C1_0001);
    let devices = Arc::new(StubDevices {
        known: vec![device("dev-1")],
        ..Default::default()
    });
    let app = state(
        ok_auth(),
        devices.clone(),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, _) = call(app, "GET", &format!("/Devices?userId={other}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(devices.for_user.lock().unwrap().as_slice(), [Some(other)]);
}

#[tokio::test]
async fn get_device_info_found_and_not_found() {
    let devices = Arc::new(StubDevices {
        known: vec![device("dev-1")],
        ..Default::default()
    });
    let app = state(
        ok_auth(),
        devices,
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, body) = call(app.clone(), "GET", "/Devices/Info?id=dev-1").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["Id"], "dev-1");

    let (status, _) = call(app, "GET", "/Devices/Info?id=nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn get_device_info_missing_id_is_bad_request() {
    let app = state(
        ok_auth(),
        Arc::new(StubDevices::default()),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, _) = call(app, "GET", "/Devices/Info").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn get_device_options_projects_the_row() {
    let devices = Arc::new(StubDevices {
        options: Some(DeviceOptionsEntity {
            id: 7,
            custom_name: Some("Living Room".to_owned()),
            device_id: "dev-1".to_owned(),
        }),
        ..Default::default()
    });
    let app = state(
        ok_auth(),
        devices,
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, body) = call(app, "GET", "/Devices/Options?id=dev-1").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["Id"], 7);
    assert_eq!(json["DeviceId"], "dev-1");
    assert_eq!(json["CustomName"], "Living Room");
}

#[tokio::test]
async fn get_device_options_absent_is_not_found() {
    let app = state(
        ok_auth(),
        Arc::new(StubDevices::default()),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, _) = call(app, "GET", "/Devices/Options?id=dev-1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn update_device_options_captures_custom_name() {
    let devices = Arc::new(StubDevices::default());
    let captured = devices.clone();
    let app = state(
        ok_auth(),
        devices,
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, _) = call_with_body(
        app,
        "POST",
        "/Devices/Options?id=dev-1",
        Body::from(r#"{"CustomName":"Den","DeviceId":"dev-1","Id":0}"#),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let updates = captured.updates.lock().unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, "dev-1");
    assert_eq!(updates[0].1.as_deref(), Some("Den"));
}

#[tokio::test]
async fn delete_devices_success_and_unknown_is_bad_request() {
    let devices = Arc::new(StubDevices {
        known: vec![device("dev-1")],
        ..Default::default()
    });
    let app = state(
        ok_auth(),
        devices,
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, _) = call(app.clone(), "DELETE", "/Devices?id=dev-1").await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // An unknown id fails the whole request.
    let (status, _) = call(app, "DELETE", "/Devices?id=dev-1&id=ghost").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// `DeleteDevice([FromQuery] string[] id)` has no comma binder: ASP.NET's
/// array binder makes each `id` key one id, whole. So a comma is part of the
/// id, and `?id=dev-1,dev-2` names no device. A blank id binds null, whose
/// `GetDevice` throws `ArgumentNullException`, a 400 before any lookup. No
/// `id` at all is no device to delete. Without a plain `id` key the indexed
/// ones bind. Every answer is Jellyfin 12.4's (measured), and a 400 logs no
/// device out.
#[tokio::test]
async fn delete_binds_ids_as_the_collection_binder_does() {
    let devices = Arc::new(StubDevices {
        known: vec![device("dev-1"), device("dev-2"), device("a,b")],
        ..Default::default()
    });
    let app = state(
        ok_auth(),
        devices.clone(),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let deleted = StatusCode::NO_CONTENT;
    let refused = StatusCode::BAD_REQUEST;
    let cases: [(&str, StatusCode, &[&str]); 32] = [
        ("", deleted, &[]),
        ("id=dev-1&id=dev-2", deleted, &["dev-1", "dev-2"]),
        ("ID=dev-2&iD=dev-1", deleted, &["dev-2", "dev-1"]),
        ("id=a,b", deleted, &["a,b"]),
        ("id=dev-1,dev-2", refused, &["dev-1,dev-2"]),
        ("id=dev-1%2Cdev-2", refused, &["dev-1,dev-2"]),
        ("id=%20dev-1", refused, &[" dev-1"]),
        ("id=dev-1&id=ghost", refused, &["dev-1", "ghost"]),
        ("id=dev-1&id=+", refused, &[]),
        ("id=", refused, &[]),
        ("id", refused, &[]),
        // Indexes count from 0, in any order, up to the first one missing.
        ("id[0]=dev-1&id[1]=dev-2", deleted, &["dev-1", "dev-2"]),
        ("id%5B1%5D=dev-2&ID[0]=dev-1", deleted, &["dev-1", "dev-2"]),
        ("id[0]=dev-1&id[2]=dev-2", deleted, &["dev-1"]),
        ("id[0]=dev-1&id[0]=dev-2", deleted, &["dev-1"]),
        ("id[1]=dev-1", deleted, &[]),
        ("id[00]=dev-1", deleted, &[]),
        ("id[]=dev-1", deleted, &[]),
        ("id[0]=dev-1&id[1]=", refused, &[]),
        ("id[0]=dev-1,dev-2", refused, &["dev-1,dev-2"]),
        // The plain key hides them.
        ("id[0]=dev-1&id=dev-2", deleted, &["dev-2"]),
        ("id=&id[0]=dev-1", refused, &[]),
        // `id.index` names the indexes; one without a value is null.
        (
            "ID.Index=x&id.index=y&id[y]=dev-2&Id[X]=dev-1",
            deleted,
            &["dev-1", "dev-2"],
        ),
        ("id.index=x&id[0]=dev-1", refused, &[]),
        ("id.index=x&id.index=X&id[x]=dev-1", deleted, &["dev-1"]),
        ("id=dev-1&id.index=x&id[x]=dev-2", deleted, &["dev-1"]),
        // With nothing under `id` the binder falls back to the empty name.
        ("[0]=dev-1&[1]=dev-2", deleted, &["dev-1", "dev-2"]),
        ("idx=1&[0]=dev-1", deleted, &["dev-1"]),
        ("index=x&[x]=dev-1", deleted, &["dev-1"]),
        ("index=x", refused, &[]),
        ("id.x=1&[0]=dev-1", deleted, &[]),
        ("=dev-1", deleted, &[]),
    ];
    for (query, expected, looked_up) in cases {
        devices.looked_up.lock().unwrap().clear();
        devices.logging_out.lock().unwrap().clear();
        let (status, _) = call(app.clone(), "DELETE", &format!("/Devices?{query}")).await;
        assert_eq!(status, expected, "{query}");
        assert_eq!(*devices.looked_up.lock().unwrap(), looked_up, "{query}");
        let logged_out = if expected == deleted { looked_up } else { &[] };
        assert_eq!(*devices.logging_out.lock().unwrap(), logged_out, "{query}");
    }
}

#[tokio::test]
async fn repeated_id_is_scalar_for_info_and_a_collection_for_delete() {
    let app = state(
        ok_auth(),
        Arc::new(StubDevices {
            known: vec![device("dev-1"), device("dev-2")],
            ..Default::default()
        }),
        Arc::new(ferrofin_api::test_support::FakeApiKeys),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeConfig),
    );
    let (status, body) = call(app.clone(), "GET", "/Devices/Info?ID=dev-1&id=ghost").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["Id"],
        "dev-1"
    );
    let (status, _) = call(app.clone(), "DELETE", "/Devices?ID=dev-1&id=ghost").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the second collection member must be validated"
    );
    let (status, _) = call(app, "DELETE", "/Devices?id=dev-1&ID=dev-2").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}
