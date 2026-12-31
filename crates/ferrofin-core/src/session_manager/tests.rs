//! Tests for [`FerrofinSessionManager`] over a real in-memory `ferrofin-db` plus the
//! real concrete sibling managers (user/device/user-data/library) and a minimal
//! fake [`DtoService`] (only its unused-here trait surface).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferrofin_db::Database;
use ferrofin_db::cluster_sessions;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::enums::PermissionKind;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::configuration::ServerConfiguration;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::{BaseItemDto, SessionInfoDto};
use ferrofin_model::secret::Secret;
use ferrofin_model::session::{ClientCapabilities, MessageCommand, SessionMessageType};
use uuid::Uuid;

use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::dto::DtoService;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, UserManager};
use ferrofin_traits::options::DtoOptions;
use ferrofin_traits::persistence::ItemPersistenceService;
use ferrofin_traits::session::{AuthenticationRequest, SessionManager};
use ferrofin_traits::session_bus::SessionMessageBus;
use ferrofin_traits::system::ServerApplicationPaths;

use super::FerrofinSessionManager;
use crate::configuration_manager::default_server_configuration;
use crate::device_manager::FerrofinDeviceManager;
use crate::event_manager::FerrofinEventManager;
use crate::item_count_service::FerrofinItemCountService;
use crate::item_persistence_service::FerrofinItemPersistenceService;
use crate::item_repository::FerrofinItemRepository;
use crate::item_type_lookup::ItemTypeLookup;
use crate::library_manager::FerrofinLibraryManager;
use crate::people_repository::FerrofinPeopleRepository;
use crate::test_support::test_db;
use crate::user_data_manager::FerrofinUserDataManager;
use crate::user_entity_ext::set_permission;
use crate::user_manager::FerrofinUserManager;

/// A config manager returning the factory-default configuration.
struct FixedConfig {
    config: ServerConfiguration,
}

#[async_trait]
impl ServerConfigurationManager for FixedConfig {
    fn application_paths(&self) -> Arc<dyn ServerApplicationPaths> {
        unreachable!("not used in these tests")
    }
    async fn configuration(&self) -> Result<Arc<ServerConfiguration>, ServiceError> {
        Ok(Arc::new(self.config.clone()))
    }
    async fn update_configuration(
        &self,
        _configuration: &ServerConfiguration,
    ) -> Result<(), ServiceError> {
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

/// A DTO service for the tests that do not look at a `NowPlayingItem`: a
/// listing of a session playing a library item still builds one, which is the
/// bare item (its id and name). [`RecordingDtoService`] serves the tests that look.
struct UnusedDtoService;

#[async_trait]
impl DtoService for UnusedDtoService {
    async fn get_base_item_dto(
        &self,
        _item: &BaseItemEntity,
        _options: &DtoOptions,
        _user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
    ) -> Result<BaseItemDto, ServiceError> {
        unreachable!("dto service is not exercised by these tests")
    }
    async fn get_base_item_dtos(
        &self,
        items: &[BaseItemEntity],
        _options: &DtoOptions,
        _user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
        _skip_visibility_check: bool,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        Ok(items
            .iter()
            .map(|row| BaseItemDto {
                id: Uuid::parse_str(&row.id).expect("item id"),
                name: row.name.clone(),
                ..BaseItemDto::default()
            })
            .collect())
    }
}

/// The real library manager over `db` — shared by the session manager under
/// test and the fixtures that write through it.
fn library_manager(db: &Database) -> Arc<FerrofinLibraryManager> {
    let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
        Arc::new(ItemTypeLookup::new());
    Arc::new(FerrofinLibraryManager::new(
        Arc::new(FerrofinItemRepository::new(db.clone(), lookup)),
        Arc::new(FerrofinItemCountService::new(db.clone())),
        Arc::new(FerrofinItemPersistenceService::new(db.clone())),
        Arc::new(FerrofinPeopleRepository::new(db.clone())),
    ))
}

/// Builds a session manager wired over `db` with the real sibling managers.
fn manager(db: &Database) -> Arc<FerrofinSessionManager> {
    manager_with_events(db).0
}

/// Inserts a minimal `Users` row with the given username, returning the row.
async fn seed_named_user(db: &Database, id: Uuid, username: &str) -> UserEntity {
    sql::query(
        r#"INSERT INTO "Users"
           ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
            "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
            "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
            "MaxActiveSessions", "MustUpdatePassword",
            "PasswordResetProviderId", "PlayDefaultAudioTrack",
            "RememberAudioSelections", "RememberSubtitleSelections",
            "RowVersion", "SubtitleMode", "SyncPlayAccess", "Username", "NormalizedUsername")
           VALUES (?1, '', 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, '', 1, 1, 1, 0, 0, 0, ?2, ?3)"#,
    )
    .bind(guid_to_db(id))
    .bind(username)
    .bind(ferrofin_util::string_extensions::upper_invariant(username))
    .execute(db.writer())
    .await
    .expect("insert user");
    sql::query_as::<UserEntity>(r#"SELECT * FROM "Users" WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .expect("fetch user")
}

#[tokio::test]
async fn log_session_activity_creates_and_reuses_a_session() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;

    let first = mgr
        .log_session_activity("Web", "1.0", "dev-1", "Chrome", "1.2.3.4", Some(&user))
        .await
        .unwrap();
    assert_eq!(first.client.as_deref(), Some("Web"));
    assert_eq!(first.device_name.as_deref(), Some("Chrome"));
    assert_eq!(first.device_id.as_deref(), Some("dev-1"));
    assert_eq!(first.server_id.as_deref(), Some("server-1"));

    // Same app+device → same session id (reused, not duplicated).
    let again = mgr
        .log_session_activity("Web", "1.1", "dev-1", "Chrome", "1.2.3.4", Some(&user))
        .await
        .unwrap();
    assert_eq!(first.id, again.id);
    assert_eq!(again.application_version.as_deref(), Some("1.1"));
}

/// `_activeConnections` is an `OrdinalIgnoreCase` dictionary: the same
/// client and device in another case, outside ASCII too, are the same
/// session, which keeps the id its first casing gave it.
#[tokio::test]
async fn the_session_pool_ignores_the_case_of_the_client_and_device() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;

    let first = mgr
        .log_session_activity("Web", "1.0", "dév-1", "Chrome", "e", Some(&user))
        .await
        .unwrap();
    let again = mgr
        .log_session_activity("WEB", "1.0", "DÉV-1", "Chrome", "e", Some(&user))
        .await
        .unwrap();
    assert_eq!(first.id, again.id);
    // The device filter ignores case the same way (`GetSessions`).
    let listed = mgr
        .get_sessions(Uuid::nil(), Some("dÉv-1"), None, None, true)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
}

/// The session id is Jellyfin's byte for byte: `GetSessionKey` is
/// `appName + deviceId + userId.ToString("N")` (v12.2 `SessionManager.cs:481`)
/// and the id its MD5 as a `Guid` "N". The expected id is the one Jellyfin
/// 12.2 answered in a parity replay for this user, client and device.
#[tokio::test]
async fn the_session_id_is_derived_from_the_client_device_and_user() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::parse_str("8f877f4cfc08426d895fc28d2d871ee4").unwrap();
    let user = seed_named_user(&db, user_id, "parity-user").await;

    let session = mgr
        .log_session_activity("parity", "12.2", "parity", "parity", "e", Some(&user))
        .await
        .unwrap();
    assert_eq!(
        session.id.as_deref(),
        Some("a870e5be90a2a7581e6e659320003bfe")
    );
}

/// Upstream commit b1e3cf1341 (in v12.0-rc7): the client name and device id
/// come from request headers, not from the token, so a user sending another
/// user's pair must get a session of their own. Before, the existing session
/// was re-attributed to the caller, who could then control the victim's
/// player without `EnableRemoteControlOfOtherUsers`.
#[tokio::test]
async fn another_users_client_and_device_does_not_take_over_their_session() {
    let db = test_db().await;
    let mgr = manager(&db);
    let alice_id = Uuid::new_v4();
    let alice = seed_named_user(&db, alice_id, "alice").await;
    let mallory_id = Uuid::new_v4();
    let mallory = seed_named_user(&db, mallory_id, "mallory").await;

    let victim = mgr
        .log_session_activity("Web", "1.0", "dev-1", "Chrome", "e", Some(&alice))
        .await
        .unwrap();
    let intruder = mgr
        .log_session_activity("Web", "1.0", "dev-1", "Chrome", "e", Some(&mallory))
        .await
        .unwrap();

    assert_ne!(
        victim.id, intruder.id,
        "each user gets a session of their own"
    );
    assert_eq!(intruder.user_id, mallory_id);
    let sessions = mgr
        .get_sessions(alice_id, None, None, None, false)
        .await
        .unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, victim.id);
    assert_eq!(
        sessions[0].user_id, alice_id,
        "the victim's session stays theirs"
    );
    let refused = mgr
        .assert_can_control(
            intruder.id.as_deref().expect("intruder id"),
            victim.id.as_deref().expect("victim id"),
        )
        .await;
    assert!(
        matches!(refused, Err(ServiceError::Forbidden(_))),
        "{refused:?}"
    );
}

/// `RequestHelpers.GetSession` logs an API-key caller's activity with no user:
/// the session's `UserId` is `Guid.Empty`, it has no `UserName`, and it is
/// keyed like any other, with the empty user id's 32 zeros
/// (`{appName}{deviceId}{Guid.Empty:N}`).
#[tokio::test]
async fn a_session_logged_without_a_user_has_none() {
    let db = test_db().await;
    let mgr = manager(&db);

    let session = mgr
        .log_session_activity("my-key", "12.2", "server-id", "Jellyfin Server", "e", None)
        .await
        .unwrap();
    assert_eq!(session.user_id, Uuid::nil());
    assert_eq!(session.user_name, None);
    assert_eq!(session.client.as_deref(), Some("my-key"));
    let again = mgr
        .log_session_activity("my-key", "12.2", "server-id", "Jellyfin Server", "e", None)
        .await
        .unwrap();
    assert_eq!(
        session.id, again.id,
        "the same key and device reuse the session"
    );
}

#[tokio::test]
async fn empty_device_name_falls_back_to_network_device() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "bob").await;

    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-x", "", "e", Some(&user))
        .await
        .unwrap();
    assert_eq!(dto.device_name.as_deref(), Some("Network Device"));
}

#[tokio::test]
async fn a_non_admin_sees_the_transcode_but_not_the_silicon() {
    // Upstream zeroes only the accelerator, so a user still sees that their own
    // stream is transcoding and to what. Dropping the whole object would hide
    // more than Jellyfin does.
    let db = test_db().await;
    // A non-admin only sees sessions connected to the bus, so this one has to
    // be registered for the redaction to be observable at all.
    let bus: Arc<dyn ferrofin_traits::session_bus::SessionMessageBus> =
        Arc::new(crate::FerrofinSessionMessageBus::new());
    let mgr = Arc::new(
        manager(&db)
            .as_ref()
            .clone()
            .with_session_bus(Arc::clone(&bus)),
    );
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "viewer").await;
    set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    let session_id = dto.id.clone().unwrap();
    mgr.report_capabilities(
        &session_id,
        &ClientCapabilities {
            supports_media_control: true,
            ..ClientCapabilities::default()
        },
    )
    .await
    .unwrap();
    bus.register(session_id, Box::new(|_| {}));

    mgr.report_transcoding_info(
        "dev-1",
        &ferrofin_model::session::TranscodingInfo {
            video_codec: Some("h264".to_owned()),
            hardware_acceleration_type: Some(
                ferrofin_model::entities::HardwareAccelerationType::nvenc,
            ),
            ..ferrofin_model::session::TranscodingInfo::default()
        },
    )
    .await
    .unwrap();

    let admin_view = mgr
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .unwrap();
    let seen = admin_view
        .iter()
        .find(|s| s.id == dto.id)
        .and_then(|s| s.transcoding_info.as_ref())
        .expect("admin sees the transcode");
    assert_eq!(
        seen.hardware_acceleration_type,
        Some(ferrofin_model::entities::HardwareAccelerationType::nvenc)
    );

    let user_view = mgr
        .get_sessions(user_id, None, None, Some(user_id), false)
        .await
        .unwrap();
    let seen = user_view
        .iter()
        .find(|s| s.id == dto.id)
        .and_then(|s| s.transcoding_info.as_ref())
        .expect("the user still sees their own transcode");
    assert_eq!(seen.video_codec.as_deref(), Some("h264"));
    assert_eq!(
        seen.hardware_acceleration_type,
        Some(ferrofin_model::entities::HardwareAccelerationType::none),
        "the accelerator must be zeroed for a non-admin"
    );
}

#[tokio::test]
async fn additional_users_add_and_remove() {
    let db = test_db().await;
    let mgr = manager(&db);
    let primary = seed_named_user(&db, Uuid::new_v4(), "primary").await;
    let guest_id = Uuid::new_v4();
    let _guest = seed_named_user(&db, guest_id, "guest").await;

    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&primary))
        .await
        .unwrap();
    let session_id = dto.id.unwrap();

    mgr.add_additional_user(&session_id, guest_id)
        .await
        .unwrap();
    let sessions = mgr
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .unwrap();
    let s = sessions
        .iter()
        .find(|s| s.id.as_deref() == Some(&session_id))
        .unwrap();
    assert_eq!(s.additional_users.as_ref().unwrap().len(), 1);

    mgr.remove_additional_user(&session_id, guest_id)
        .await
        .unwrap();
    let sessions = mgr
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .unwrap();
    let s = sessions
        .iter()
        .find(|s| s.id.as_deref() == Some(&session_id))
        .unwrap();
    let additional_users = s.additional_users.as_ref().unwrap();
    assert!(additional_users.is_empty(), "{additional_users:?}");
}

#[tokio::test]
async fn adding_the_primary_user_as_additional_is_rejected() {
    let db = test_db().await;
    let mgr = manager(&db);
    let primary_id = Uuid::new_v4();
    let primary = seed_named_user(&db, primary_id, "primary").await;
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&primary))
        .await
        .unwrap();
    let err = mgr
        .add_additional_user(&dto.id.unwrap(), primary_id)
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::InvalidInput(_)));
}

#[tokio::test]
async fn adding_a_user_that_does_not_exist_is_rejected() {
    let db = test_db().await;
    let mgr = manager(&db);
    let primary = seed_named_user(&db, Uuid::new_v4(), "primary").await;
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&primary))
        .await
        .unwrap();
    let session_id = dto.id.unwrap();
    for missing in [Uuid::new_v4(), Uuid::nil()] {
        let err = mgr
            .add_additional_user(&session_id, missing)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::InvalidInput(_)),
            "{missing}: {err:?}"
        );
    }
    let sessions = mgr
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .unwrap();
    let s = sessions
        .iter()
        .find(|s| s.id.as_deref() == Some(&session_id))
        .unwrap();
    let additional_users = s.additional_users.as_ref().unwrap();
    assert!(additional_users.is_empty(), "{additional_users:?}");
}

/// `AddAdditionalUser` checks the session's own user and the users already
/// attached before it reads the user (`GetUserById`), and reads it only for a
/// user not attached yet: with the database closed, attaching an attached
/// guest again still succeeds and the primary user is still refused.
#[tokio::test]
async fn attaching_an_attached_or_primary_user_never_reads_the_user() {
    let db = test_db().await;
    let mgr = manager(&db);
    let primary_id = Uuid::new_v4();
    let primary = seed_named_user(&db, primary_id, "primary").await;
    let guest_id = Uuid::new_v4();
    seed_named_user(&db, guest_id, "guest").await;
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&primary))
        .await
        .unwrap();
    let session_id = dto.id.unwrap();
    mgr.add_additional_user(&session_id, guest_id)
        .await
        .unwrap();
    // On SQLite every read fails from here on, as the single-process cache
    // answers; on PostgreSQL the session rows stay the truth and fail closed.
    if ferrofin_db::test_support::is_sqlite(&db) {
        db.pool().close().await;
    }
    mgr.add_additional_user(&session_id, guest_id)
        .await
        .unwrap();
    let err = mgr
        .add_additional_user(&session_id, primary_id)
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::InvalidInput(_)), "{err:?}");
    // Attached once, not twice: read from memory, since the pool is closed.
    let sessions = mgr.sessions.lock().await;
    let session = sessions.values().find(|s| s.id == session_id).unwrap();
    let names: Vec<_> = session
        .additional_users
        .iter()
        .map(|u| u.user_name.as_deref())
        .collect();
    assert_eq!(names, [Some("guest")]);
}

#[tokio::test]
async fn report_capabilities_updates_session_and_persists() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    let session_id = dto.id.unwrap();

    let caps = ClientCapabilities {
        supports_media_control: true,
        ..ClientCapabilities::default()
    };
    mgr.report_capabilities(&session_id, &caps).await.unwrap();

    let sessions = mgr
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .unwrap();
    let s = sessions
        .iter()
        .find(|s| s.id.as_deref() == Some(&session_id))
        .unwrap();
    assert!(s.supports_media_control);
}

#[tokio::test]
async fn bus_connected_session_is_controllable_and_receives_play() {
    let db = test_db().await;
    let bus: Arc<dyn ferrofin_traits::session_bus::SessionMessageBus> =
        Arc::new(crate::FerrofinSessionMessageBus::new());
    let mgr = Arc::new(
        manager(&db)
            .as_ref()
            .clone()
            .with_session_bus(Arc::clone(&bus)),
    );
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "alice").await;
    set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();
    let dto = mgr
        .log_session_activity("TV App", "1.0", "dev-tv", "Living Room", "e", Some(&user))
        .await
        .unwrap();
    let session_id = dto.id.unwrap();
    mgr.report_capabilities(
        &session_id,
        &ClientCapabilities {
            supports_media_control: true,
            ..ClientCapabilities::default()
        },
    )
    .await
    .unwrap();

    // Not yet connected → not remote-controllable, not listed as castable.
    let listed = mgr
        .get_sessions(user_id, None, None, Some(user_id), false)
        .await
        .unwrap();
    assert!(listed.is_empty(), "{listed:?}");

    // The `/socket` handler registers a sink on the bus for this session.
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_received = Arc::clone(&received);
    bus.register(
        session_id.clone(),
        Box::new(move |msg| sink_received.lock().unwrap().push(msg)),
    );

    let listed = mgr
        .get_sessions(user_id, None, None, Some(user_id), false)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].supports_remote_control);
    assert!(listed[0].is_active);

    // A Play command reaches the session over the bus.
    let play = ferrofin_model::session::PlayRequest {
        item_ids: vec![Uuid::new_v4()],
        play_command: ferrofin_model::session::PlayCommand::PlayNow,
        ..ferrofin_model::session::PlayRequest::default()
    };
    mgr.send_play_command("", &session_id, &play).await.unwrap();
    let messages = received.lock().unwrap();
    assert_eq!(messages.len(), 1);
    let envelope: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
    assert_eq!(envelope["MessageType"], "Play");
    assert_eq!(envelope["Data"]["PlayCommand"], "PlayNow");
}

#[tokio::test]
async fn report_now_viewing_rejects_bad_id() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    let err = mgr
        .report_now_viewing_item(&dto.id.unwrap(), "not-a-uuid")
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::InvalidInput(_)));
}

#[tokio::test]
async fn authenticate_direct_opens_a_session_and_mints_a_token() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "alice").await;
    set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();

    let request = AuthenticationRequest {
        user_id: Some(user_id),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some("dev-1".to_owned()),
        device_name: Some("Chrome".to_owned()),
        remote_endpoint: Some("1.2.3.4".to_owned()),
        ..AuthenticationRequest::default()
    };
    let result = mgr.authenticate_direct(&request).await.unwrap();
    let session: &SessionInfoDto = &result.session;
    assert_eq!(session.user_id, user_id);
    assert_eq!(session.server_id.as_deref(), Some("server-1"));

    // The result carries a non-empty minted access token (the bug: it used to be
    // dropped, leaving the API's `AccessToken` null).
    assert!(
        !result.access_token.expose().is_empty(),
        "authenticate returns a non-empty access token"
    );

    // A device row (with an access token) now exists for the user, and it is the
    // *same* token the result returned.
    let persisted: String =
        sql::query_scalar(r#"SELECT "AccessToken" FROM "Devices" WHERE "DeviceId" = ?1"#)
            .bind("dev-1")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_ne!(persisted, "");
    assert_eq!(
        result.access_token.expose(),
        persisted.as_str(),
        "the returned token equals the persisted Devices.AccessToken"
    );

    // The freshly minted token resolves back to a session.
    let resolved = mgr
        .get_session_by_authentication_token(result.access_token.expose(), "dev-1", "1.2.3.4")
        .await
        .unwrap();
    assert_eq!(resolved.user_id, user_id);
}

/// The minted `Devices` row is what upstream's `Device` constructor writes:
/// `IsActive` never set (0), and `DateCreated` copied into `DateModified` and
/// `DateLastActivity`, so the three hold one instant.
#[tokio::test]
async fn a_minted_device_row_is_inactive_with_one_instant_in_its_dates() {
    use ferrofin_traits::devices::{DeviceManager as _, DeviceQuery};
    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "alice").await;
    set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();
    let request = AuthenticationRequest {
        user_id: Some(user_id),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some("dev-1".to_owned()),
        device_name: Some("Chrome".to_owned()),
        remote_endpoint: Some("1.2.3.4".to_owned()),
        ..AuthenticationRequest::default()
    };
    mgr.authenticate_direct(&request).await.unwrap();

    let devices = FerrofinDeviceManager::new(db.clone())
        .get_devices(&DeviceQuery::default())
        .await
        .unwrap();
    let [device] = devices.items.as_slice() else {
        panic!("one device row, got {}", devices.items.len());
    };
    assert!(!device.is_active, "upstream never sets Device.IsActive");
    assert_eq!(
        device.date_modified, device.date_created,
        "DateModified = DateCreated"
    );
    assert_eq!(
        device.date_last_activity, device.date_created,
        "DateLastActivity = DateCreated"
    );
}

/// Upstream throws one message from `UserManager.AuthenticateUser` (no such
/// user) and `AuthenticateNewSessionInternal` (wrong password), so a caller
/// cannot tell them apart. The two are written in different managers here.
#[tokio::test]
async fn unknown_user_and_wrong_password_fail_with_one_message() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "bob").await;
    set_permission(&db, &user.id, PermissionKind::EnableRemoteAccess, true)
        .await
        .unwrap();
    FerrofinUserManager::new(db.clone())
        .change_password(user_id, "right")
        .await
        .unwrap();

    let attempt = |username: &str| AuthenticationRequest {
        username: Some(username.to_owned()),
        password: Some(Secret::new("guess")),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some("dev-1".to_owned()),
        device_name: Some("Firefox".to_owned()),
        remote_endpoint: Some("127.0.0.1".to_owned()),
        ..AuthenticationRequest::default()
    };
    let unknown = mgr.authenticate_new_session(&attempt("nobody")).await;
    let wrong = mgr.authenticate_new_session(&attempt("bob")).await;
    let (Err(ServiceError::Unauthorized(unknown)), Err(ServiceError::Unauthorized(wrong))) =
        (unknown, wrong)
    else {
        panic!("both must be an authentication failure");
    };
    assert_eq!(unknown, wrong);
    assert_eq!(unknown, "Invalid username or password entered.");
}

/// The login routes answer every refusal with one body, so the log is the only
/// place left that says why. These three happen once the password is settled,
/// each logged where it is decided.
#[tokio::test]
async fn refused_logins_log_their_reason() {
    let db = test_db().await;
    let mgr = manager(&db);
    let logs = crate::test_support::CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(logs.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let attempt = |username: &str, remote: &str| AuthenticationRequest {
        username: Some(username.to_owned()),
        password: Some(Secret::new("")),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some("dev-1".to_owned()),
        device_name: Some("Firefox".to_owned()),
        remote_endpoint: Some(remote.to_owned()),
        ..AuthenticationRequest::default()
    };

    // No `EnableRemoteAccess`, from outside the local network.
    let remote = seed_named_user(&db, Uuid::new_v4(), "remote").await;
    set_permission(&db, &remote.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();
    let refused = mgr
        .authenticate_new_session(&attempt("remote", "1.2.3.4"))
        .await;
    assert!(matches!(refused, Err(ServiceError::Forbidden(_))));

    // No `EnableAllDevices`, and this device is not on the user's list.
    let bound = seed_named_user(&db, Uuid::new_v4(), "bound").await;
    set_permission(&db, &bound.id, PermissionKind::EnableRemoteAccess, true)
        .await
        .unwrap();
    let refused = mgr
        .authenticate_new_session(&attempt("bound", "127.0.0.1"))
        .await;
    assert!(matches!(refused, Err(ServiceError::Forbidden(_))));

    // One session allowed, and the first login holds it.
    let capped_id = Uuid::new_v4();
    let capped = seed_named_user(&db, capped_id, "capped").await;
    FerrofinUserManager::new(db.clone())
        .update_policy(
            capped_id,
            &ferrofin_model::users::UserPolicy {
                max_active_sessions: 1,
                ..ferrofin_model::users::UserPolicy::default()
            },
        )
        .await
        .unwrap();
    for permission in [
        PermissionKind::EnableRemoteAccess,
        PermissionKind::EnableAllDevices,
    ] {
        set_permission(&db, &capped.id, permission, true)
            .await
            .unwrap();
    }
    let request = attempt("capped", "127.0.0.1");
    mgr.authenticate_new_session(&request).await.unwrap();
    let refused = mgr.authenticate_new_session(&request).await;
    assert!(matches!(refused, Err(ServiceError::Forbidden(_))));

    let log = logs.text();
    let missing: Vec<&str> = ["remote_access", "device", "max_sessions"]
        .into_iter()
        .filter(|reason| {
            !log.lines().any(|line| {
                line.contains("login failed") && line.contains(&format!("reason=\"{reason}\""))
            })
        })
        .collect();
    assert!(missing.is_empty(), "no line for {missing:?} in: {log}");
}

#[tokio::test]
async fn a_draining_session_manager_refuses_new_logins_and_keeps_the_existing_session() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "draining").await;
    for permission in [
        PermissionKind::EnableAllDevices,
        PermissionKind::EnableRemoteAccess,
    ] {
        set_permission(&db, &user.id, permission, true)
            .await
            .unwrap();
    }
    let request = |device: &str| AuthenticationRequest {
        username: Some("draining".to_owned()),
        password: Some(Secret::new("")),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some(device.to_owned()),
        device_name: Some("Firefox".to_owned()),
        remote_endpoint: Some("127.0.0.1".to_owned()),
        ..AuthenticationRequest::default()
    };

    let existing = mgr
        .authenticate_new_session(&request("dev-1"))
        .await
        .unwrap();
    mgr.begin_draining();
    let refused = mgr.authenticate_new_session(&request("dev-2")).await;
    assert!(
        matches!(refused, Err(ServiceError::Busy { .. })),
        "a new session is refused during the drain: {refused:?}"
    );
    // The session admitted before the drain keeps its token.
    let continued = mgr
        .get_session_by_authentication_token(existing.access_token.expose(), "dev-1", "127.0.0.1")
        .await
        .expect("the existing session continues");
    assert_eq!(continued.user_id, user_id);
}

#[tokio::test]
async fn authenticate_new_session_enforces_password_and_returns_the_token() {
    // The interactive path (`authenticate_new_session`) runs the password check
    // (empty password authenticates a passwordless user) and must return the same
    // minted token it persists — the fix that lets the API echo `AccessToken`.
    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "bob").await;
    set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();

    let request = AuthenticationRequest {
        username: Some("bob".to_owned()),
        password: Some(Secret::new("")),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some("dev-9".to_owned()),
        device_name: Some("Firefox".to_owned()),
        remote_endpoint: Some("1.2.3.4".to_owned()),
        ..AuthenticationRequest::default()
    };
    assert!(matches!(
        mgr.authenticate_new_session(&request).await,
        Err(ServiceError::Forbidden(_))
    ));
    set_permission(&db, &user.id, PermissionKind::EnableRemoteAccess, true)
        .await
        .unwrap();
    let result = mgr.authenticate_new_session(&request).await.unwrap();
    assert_eq!(result.session.user_id, user_id);
    assert!(
        !result.access_token.expose().is_empty(),
        "authenticate_new_session returns a non-empty token"
    );
    // `User` is the signed-in user's DTO, carrying this login's stamp.
    assert_eq!(result.user.id, user_id);
    assert_eq!(result.user.name.as_deref(), Some("bob"));
    assert!(result.user.last_login_date.is_some());

    let persisted: String =
        sql::query_scalar(r#"SELECT "AccessToken" FROM "Devices" WHERE "DeviceId" = ?1"#)
            .bind("dev-9")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(result.access_token.expose(), persisted.as_str());

    // The token authenticates future requests.
    let resolved = mgr
        .get_session_by_authentication_token(result.access_token.expose(), "dev-9", "1.2.3.4")
        .await
        .unwrap();
    assert_eq!(resolved.user_id, user_id);
}

#[tokio::test]
async fn authenticate_requires_the_mandatory_fields() {
    let db = test_db().await;
    let mgr = manager(&db);
    let err = mgr
        .authenticate_direct(&AuthenticationRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::InvalidInput(_)));
}

#[tokio::test]
async fn authenticate_unknown_user_is_unauthorized() {
    let db = test_db().await;
    let mgr = manager(&db);
    let request = AuthenticationRequest {
        username: Some("ghost".to_owned()),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some("dev-1".to_owned()),
        device_name: Some("Chrome".to_owned()),
        ..AuthenticationRequest::default()
    };
    let err = mgr.authenticate_direct(&request).await.unwrap_err();
    assert!(matches!(err, ServiceError::Unauthorized(_)));
}

#[tokio::test]
async fn logout_by_token_ends_the_session() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "alice").await;
    set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();
    let request = AuthenticationRequest {
        user_id: Some(user_id),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some("dev-1".to_owned()),
        device_name: Some("Chrome".to_owned()),
        ..AuthenticationRequest::default()
    };
    let token = mgr
        .authenticate_direct(&request)
        .await
        .unwrap()
        .access_token;

    mgr.logout(token.expose()).await.unwrap();

    // The device row is gone and the token no longer resolves.
    let count: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "Devices""#)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
    let err = mgr
        .get_session_by_authentication_token(token.expose(), "dev-1", "e")
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::Unauthorized(_)));
}

/// Signs `user` in on `device_id` (`AuthenticateDirect`), returning the token.
async fn sign_in(mgr: &FerrofinSessionManager, user_id: Uuid, device_id: &str) -> String {
    let request = AuthenticationRequest {
        user_id: Some(user_id),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some(device_id.to_owned()),
        device_name: Some(device_id.to_owned()),
        ..AuthenticationRequest::default()
    };
    mgr.authenticate_direct(&request)
        .await
        .unwrap()
        .access_token
        .expose()
        .to_owned()
}

/// Every stored device id, sorted, as the device manager lists them.
async fn device_ids(db: &Database) -> Vec<String> {
    use ferrofin_traits::devices::{DeviceManager, DeviceQuery};
    let mut ids: Vec<String> = FerrofinDeviceManager::new(db.clone())
        .get_devices(&DeviceQuery::default())
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|d| d.device_id)
        .collect();
    ids.sort();
    ids
}

/// `SessionManager.RevokeUserTokens(userId, currentAccessToken)`: every device
/// of the user except the one holding `currentAccessToken` (compared ignoring
/// case) is logged out (`Logout(Device)`: the device row goes and its sessions
/// end), and nobody else's device is touched. Password change, user deletion
/// and disabling a user all rely on it.
#[tokio::test]
async fn revoking_a_users_tokens_keeps_only_the_current_device() {
    let db = test_db().await;
    let mgr = manager(&db);
    let alice_id = Uuid::new_v4();
    let alice = seed_named_user(&db, alice_id, "alice").await;
    let bob_id = Uuid::new_v4();
    let bob = seed_named_user(&db, bob_id, "bob").await;
    for user in [&alice, &bob] {
        set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
            .await
            .unwrap();
    }
    let current = sign_in(&mgr, alice_id, "alice-phone").await;
    let other = sign_in(&mgr, alice_id, "alice-tv").await;
    let bobs = sign_in(&mgr, bob_id, "bob-laptop").await;
    mgr.log_session_activity("Web", "1.0", "alice-tv", "TV", "e", Some(&alice))
        .await
        .unwrap();
    let on_tv = |sessions: &[SessionInfoDto]| {
        sessions
            .iter()
            .any(|s| s.device_id.as_deref() == Some("alice-tv"))
    };
    let sessions = mgr
        .get_sessions(alice_id, None, None, None, false)
        .await
        .unwrap();
    assert!(on_tv(&sessions), "the TV has a live session to end");

    mgr.revoke_user_tokens(alice_id, &current.to_uppercase())
        .await
        .unwrap();

    assert_eq!(device_ids(&db).await, ["alice-phone", "bob-laptop"]);
    for (token, device) in [(&current, "alice-phone"), (&bobs, "bob-laptop")] {
        mgr.get_session_by_authentication_token(token, device, "e")
            .await
            .unwrap_or_else(|e| panic!("{device} keeps its token: {e}"));
    }
    let err = mgr
        .get_session_by_authentication_token(&other, "alice-tv", "e")
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::Unauthorized(_)), "{err:?}");
    let sessions = mgr
        .get_sessions(alice_id, None, None, None, false)
        .await
        .unwrap();
    assert!(!on_tv(&sessions), "the revoked device's session ended");

    // With no current token, every device of the user goes (user deletion,
    // and a disable through the policy).
    mgr.revoke_user_tokens(alice_id, "").await.unwrap();
    assert_eq!(device_ids(&db).await, ["bob-laptop"]);
}

#[tokio::test]
async fn get_sessions_non_admin_sees_only_own() {
    let db = test_db().await;
    let mgr = manager(&db);
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let alice = seed_named_user(&db, alice_id, "alice").await;
    let bob = seed_named_user(&db, bob_id, "bob").await;
    mgr.log_session_activity("Web", "1.0", "a", "A", "e", Some(&alice))
        .await
        .unwrap();
    mgr.log_session_activity("Web", "1.0", "b", "B", "e", Some(&bob))
        .await
        .unwrap();

    // Alice (non-admin) sees only her own session.
    let sessions = mgr
        .get_sessions(alice_id, None, None, None, false)
        .await
        .unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].user_id, alice_id);
}

#[tokio::test]
async fn get_sessions_admin_sees_all() {
    let db = test_db().await;
    let mgr = manager(&db);
    let admin_id = Uuid::new_v4();
    let admin = seed_named_user(&db, admin_id, "admin").await;
    set_permission(&db, &admin.id, PermissionKind::IsAdministrator, true)
        .await
        .unwrap();
    let other = seed_named_user(&db, Uuid::new_v4(), "other").await;
    mgr.log_session_activity("Web", "1.0", "a", "A", "e", Some(&admin))
        .await
        .unwrap();
    mgr.log_session_activity("Web", "1.0", "b", "B", "e", Some(&other))
        .await
        .unwrap();

    let sessions = mgr
        .get_sessions(admin_id, None, None, None, false)
        .await
        .unwrap();
    assert_eq!(sessions.len(), 2);
}

#[tokio::test]
async fn broadcast_pushes_to_the_sessions_bus_sink() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "alice").await;
    let (_, pushes) = cast_target(&mgr, bus.as_ref(), &user, "dev-1").await;

    mgr.send_message_to_user_sessions(&[user_id], SessionMessageType::RestartRequired, "")
        .await
        .unwrap();
    let pushes = pushes.lock().unwrap();
    assert_eq!(pushes.len(), 1);
    let frame: serde_json::Value = serde_json::from_str(&pushes[0]).unwrap();
    assert_eq!(frame["MessageType"], "RestartRequired");
}

/// A bus that reports every session connected, or none, and records at each
/// delivery whether the session table's lock was free.
struct ProbeBus {
    connected: bool,
    sessions: Arc<tokio::sync::Mutex<std::collections::HashMap<String, super::SessionInfo>>>,
    lock_free_at_send: Mutex<Vec<bool>>,
}

impl SessionMessageBus for ProbeBus {
    fn register(
        &self,
        _session_id: String,
        _sink: ferrofin_traits::session_bus::MessageSink,
    ) -> ferrofin_traits::session_bus::SinkToken {
        0
    }
    fn unregister(
        &self,
        _session_id: &str,
        _token: ferrofin_traits::session_bus::SinkToken,
    ) -> bool {
        false
    }
    fn disconnect(&self, _session_id: &str) {}
    fn send(&self, _session_id: &str, _message: String) -> bool {
        let free = self.sessions.try_lock().is_ok();
        self.lock_free_at_send.lock().unwrap().push(free);
        self.connected
    }
    fn is_connected(&self, _session_id: &str) -> bool {
        self.connected
    }
}

/// A copy of [`manager`] over `db` wired to a [`ProbeBus`], plus that bus,
/// with one session of a new user, whose id it returns.
async fn probed_manager(
    db: &Database,
    connected: bool,
) -> (FerrofinSessionManager, Arc<ProbeBus>, Uuid) {
    let plain = manager(db);
    let bus = Arc::new(ProbeBus {
        connected,
        sessions: Arc::clone(&plain.sessions),
        lock_free_at_send: Mutex::new(Vec::new()),
    });
    let mgr = plain
        .as_ref()
        .clone()
        .with_session_bus(Arc::clone(&bus) as Arc<dyn SessionMessageBus>);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(db, user_id, "alice").await;
    mgr.log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    (mgr, bus, user_id)
}

/// A broadcast hands its message to the bus with the session lock released,
/// so delivery never holds up playback reports, session upserts or
/// capability reports.
#[tokio::test]
async fn broadcast_delivers_with_the_session_lock_released() {
    let db = test_db().await;
    let (mgr, bus, user_id) = probed_manager(&db, true).await;

    mgr.send_message_to_user_sessions(&[user_id], SessionMessageType::RestartRequired, "")
        .await
        .unwrap();
    assert_eq!(*bus.lock_free_at_send.lock().unwrap(), [true]);
}

/// The session pool keeps every client active within the idle window, so a
/// broadcast's predicate routinely matches sessions that have no live socket
/// at all. Those must cost nothing: no bus delivery is attempted for them.
#[tokio::test]
async fn a_broadcast_no_one_can_receive_attempts_no_delivery() {
    let db = test_db().await;
    let (mgr, bus, user_id) = probed_manager(&db, false).await;

    mgr.send_message_to_user_sessions(&[user_id], SessionMessageType::RestartRequired, "")
        .await
        .unwrap();
    assert!(
        bus.lock_free_at_send.lock().unwrap().is_empty(),
        "no session has a registered sink, so the bus must never be asked to deliver",
    );
}

/// C# `SendMessageToAdminSessions` reaches every session holding an
/// administrator, as its primary or an additional user, and no other; a
/// policy saved through the server reaches the next push.
#[tokio::test]
async fn an_admin_push_reaches_the_sessions_holding_an_administrator() {
    let db = test_db().await;
    // As the server runs: the permission is read from the policy cache.
    db.enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
    let (mgr, bus) = cast_manager(&db);
    let admin = seed_named_user(&db, Uuid::new_v4(), "admin").await;
    let viewer = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let (_, admin_pushes) = cast_target(&mgr, bus.as_ref(), &admin, "admin").await;
    let (_, viewer_pushes) = cast_target(&mgr, bus.as_ref(), &viewer, "viewer").await;
    // The viewer's TV, which the admin joined.
    let shared = mgr
        .log_session_activity("Web", "1.0", "shared", "TV", "e", Some(&viewer))
        .await
        .unwrap()
        .id
        .unwrap();
    mgr.add_additional_user(&shared, Uuid::parse_str(&admin.id).unwrap())
        .await
        .unwrap();
    let shared_pushes = listen(bus.as_ref(), &shared);

    for administrator in [true, false] {
        set_permission(
            &db,
            &admin.id,
            PermissionKind::IsAdministrator,
            administrator,
        )
        .await
        .unwrap();
        mgr.send_message_to_admin_sessions(SessionMessageType::RefreshProgress, "{}")
            .await
            .unwrap();
    }
    assert_eq!(
        admin_pushes.lock().unwrap().len(),
        1,
        "only while an administrator"
    );
    assert_eq!(
        shared_pushes.lock().unwrap().len(),
        1,
        "an additional administrator counts"
    );
    assert!(viewer_pushes.lock().unwrap().is_empty());
}

/// `RecordingNotifier.SendMessage` sends to the users `HasPermission` says
/// hold `EnableLiveTvAccess` (gl-1746): the permission itself, so an
/// administrator without it gets nothing and a user with it gets the push.
#[tokio::test]
async fn a_permission_push_reaches_only_the_users_holding_it() {
    let db = test_db().await;
    db.enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
    let (mgr, bus) = cast_manager(&db);
    let admin = seed_named_user(&db, Uuid::new_v4(), "admin").await;
    let viewer = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let (_, admin_pushes) = cast_target(&mgr, bus.as_ref(), &admin, "admin").await;
    let (_, viewer_pushes) = cast_target(&mgr, bus.as_ref(), &viewer, "viewer").await;
    for (user, kind, value) in [
        (&admin, PermissionKind::IsAdministrator, true),
        (&admin, PermissionKind::EnableLiveTvAccess, false),
        (&viewer, PermissionKind::EnableLiveTvAccess, true),
    ] {
        set_permission(&db, &user.id, kind, value).await.unwrap();
    }

    mgr.send_message_to_sessions_with_permission(
        PermissionKind::EnableLiveTvAccess,
        SessionMessageType::TimerCreated,
        "{}",
    )
    .await
    .unwrap();
    assert!(admin_pushes.lock().unwrap().is_empty());
    assert_eq!(viewer_pushes.lock().unwrap().len(), 1);
}

/// A scan pushes RefreshProgress once a second per library (gl-1312): the push
/// reads no policy of a user it cannot reach, and none it has cached.
#[tokio::test]
async fn an_admin_push_reads_only_the_uncached_policies_it_can_reach() {
    let db = test_db().await;
    db.enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
    let (mgr, bus) = cast_manager(&db);
    let admin = seed_named_user(&db, Uuid::new_v4(), "admin").await;
    let away = seed_named_user(&db, Uuid::new_v4(), "away").await;
    for user in [&admin, &away] {
        set_permission(&db, &user.id, PermissionKind::IsAdministrator, true)
            .await
            .unwrap();
    }
    let (_, pushes) = cast_target(&mgr, bus.as_ref(), &admin, "admin").await;
    // An administrator's session nobody listens on, its policy not cached.
    mgr.log_session_activity("Web", "1.0", "away", "TV", "e", Some(&away))
        .await
        .unwrap();
    db.invalidate_user_policy(&away.id);
    assert!(
        crate::user_entity_ext::cached_permission(&db, &admin.id, PermissionKind::IsAdministrator)
            .await
            .unwrap()
    );
    if ferrofin_db::test_support::is_sqlite(&db) {
        db.pool().close().await;
    }

    mgr.send_message_to_admin_sessions(SessionMessageType::RefreshProgress, "{}")
        .await
        .expect("the push reads no uncached policies");
    assert_eq!(pushes.lock().unwrap().len(), 1);
}

/// [`manager`] whose user-data manager announces its saves to the manager's
/// sessions, as the composition root wires them, plus the bus it pushes on.
fn manager_announcing_user_data(
    db: &Database,
) -> (Arc<FerrofinSessionManager>, Arc<dyn SessionMessageBus>) {
    let config: Arc<dyn ServerConfigurationManager> = Arc::new(FixedConfig {
        config: default_server_configuration(),
    });
    let user_data = Arc::new(FerrofinUserDataManager::new(db.clone(), config));
    let bus: Arc<dyn SessionMessageBus> = Arc::new(crate::FerrofinSessionMessageBus::new());
    let mgr = Arc::new(
        FerrofinSessionManager::new(
            Arc::new(FerrofinUserManager::new(db.clone())),
            Arc::new(FerrofinDeviceManager::new(db.clone())),
            user_data.clone(),
            library_manager(db),
            Arc::new(UnusedDtoService),
            Arc::new(FerrofinEventManager::new()),
            db.clone(),
            "server-1".to_owned(),
        )
        .with_session_bus(Arc::clone(&bus)),
    );
    let sessions: Arc<dyn SessionManager> = mgr.clone();
    user_data.set_user_data_changed_sink(Arc::new(crate::user_data_manager::SessionUserDataSink(
        Arc::downgrade(&sessions),
    )));
    (mgr, bus)
}

// A stop reported from one device reaches the same user's OTHER sessions as
// `UserDataChanged`, which keeps resume positions in sync between devices, and
// never another user's. A progress report is not announced, as upstream's
// `UserDataChangeNotifier` skips `PlaybackProgress` saves.
#[tokio::test]
async fn playback_stop_pushes_user_data_changed_to_the_users_other_sessions_and_progress_does_not()
{
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::PlaybackProgressInfo;

    let db = test_db().await;
    let (mgr, bus) = manager_announcing_user_data(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "shared").await;
    let other_id = Uuid::new_v4();
    let other = seed_named_user(&db, other_id, "other").await;
    let item_id = Uuid::new_v4();
    crate::test_support::seed_item(&db, item_id, BaseItemKind::Movie).await;

    // The same user on two devices, plus an unrelated user's session.
    let tv = mgr
        .log_session_activity("wolphin", "1.0", "dev-tv", "Shield", "e", Some(&user))
        .await
        .unwrap();
    let web = mgr
        .log_session_activity("Jellyfin Web", "1.0", "dev-web", "Mac", "e", Some(&user))
        .await
        .unwrap();
    let other_session = mgr
        .log_session_activity("Web", "1.0", "dev-o", "PC", "e", Some(&other))
        .await
        .unwrap();

    let web_pushes = listen(bus.as_ref(), &web.id.unwrap());
    let other_pushes = listen(bus.as_ref(), &other_session.id.unwrap());

    let info = PlaybackProgressInfo {
        session_id: tv.id.clone(),
        item_id,
        position_ticks: Some(1000),
        ..PlaybackProgressInfo::default()
    };
    mgr.on_playback_progress(&info, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    // A progress report is never announced (`UserDataChangeNotifier`) …
    assert!(web_pushes.lock().unwrap().is_empty());

    let stop = ferrofin_model::session::PlaybackStopInfo {
        session_id: tv.id.clone(),
        item_id,
        position_ticks: Some(2000),
        ..ferrofin_model::session::PlaybackStopInfo::default()
    };
    mgr.on_playback_stopped(&stop).await.unwrap();
    // … the stop is, to the same user's other device, once its batch window
    // closes (polled up to a deadline, so a loaded host does not fail it) …
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while web_pushes.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let frames: Vec<serde_json::Value> = web_pushes
        .lock()
        .unwrap()
        .iter()
        .map(|raw| serde_json::from_str(raw).unwrap())
        .filter(|frame: &serde_json::Value| frame["MessageType"] == "UserDataChanged")
        .collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["Data"]["UserId"], user_id.simple().to_string());
    assert_eq!(
        frames[0]["Data"]["UserDataList"][0]["ItemId"],
        item_id.simple().to_string()
    );
    // … and the unrelated user's session hears nothing.
    assert!(other_pushes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn send_message_command_accepts_any_existing_session() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    let session_id = dto.id.unwrap();

    let command = MessageCommand {
        text: "hi".to_owned(),
        ..MessageCommand::default()
    };
    // Jellyfin's SendMessageToSession hands the message to whatever controllers the
    // session has (here none → a no-op) and returns success — it does NOT gate on
    // remote-control support or an open connection.
    mgr.send_message_command("", &session_id, &command)
        .await
        .unwrap();

    // A command to a session that does not exist is a NotFound (C#
    // GetSessionToRemoteControl → ResourceNotFoundException → 404).
    let err = mgr
        .send_message_command("", &Uuid::new_v4().to_string(), &command)
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::NotFound(_)));
}

#[tokio::test]
async fn report_session_ended_removes_the_session() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    let session_id = dto.id.unwrap();

    mgr.report_session_ended(&session_id).await.unwrap();
    let sessions = mgr
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .unwrap();
    assert!(sessions.is_empty(), "{sessions:?}");
}

/// Every session event raised since the last call.
fn raised(
    events: &mut tokio::sync::broadcast::Receiver<ferrofin_traits::session::SessionEvent>,
) -> Vec<ferrofin_traits::session::SessionEvent> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

/// The `ISessionManager` events `SessionInfoWebSocketListener` listens to are
/// raised once per change: a new session raises `SessionStarted` and, its
/// `LastActivityDate` being `DateTime.MinValue` upstream, also
/// `SessionActivity`; a request on a session active within the last 10 s
/// raises neither (`GetSessionInfo` → `OnSessionStarted` only on creation; see
/// `session_activity_is_raised_only_past_ten_idle_seconds`); each
/// playback report raises its own, with `IsAutomated` carried through
/// (`SessionManager.cs:961`); and a session ends once, however it leaves the
/// pool, while ending an unknown one raises nothing (`ReportSessionEnded`).
#[tokio::test]
async fn each_session_change_raises_its_websocket_event_once() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::{PlaybackProgressInfo, PlaybackStartInfo, PlaybackStopInfo};
    use ferrofin_traits::session::SessionEvent;

    let db = test_db().await;
    let mgr = manager(&db);
    let mut events = mgr
        .subscribe_session_events()
        .expect("the session manager raises events");
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let item_id = Uuid::new_v4();
    crate::test_support::seed_item(&db, item_id, BaseItemKind::Movie).await;

    let session_id = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap()
        .id
        .unwrap();
    assert_eq!(
        raised(&mut events),
        [SessionEvent::SessionStarted, SessionEvent::SessionActivity]
    );
    mgr.log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    assert_eq!(raised(&mut events), [], "a known session starts nothing");

    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: Some(session_id.clone()),
        item_id,
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();
    assert_eq!(raised(&mut events), [SessionEvent::PlaybackStart]);
    for is_automated in [false, true] {
        let progress = PlaybackProgressInfo {
            session_id: Some(session_id.clone()),
            item_id,
            ..PlaybackProgressInfo::default()
        };
        mgr.on_playback_progress(&progress, is_automated)
            .await
            .unwrap();
        assert_eq!(
            raised(&mut events),
            [SessionEvent::PlaybackProgress { is_automated }]
        );
    }
    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: Some(session_id.clone()),
        item_id,
        ..PlaybackStopInfo::default()
    })
    .await
    .unwrap();
    assert_eq!(raised(&mut events), [SessionEvent::PlaybackStopped]);

    mgr.close_if_needed(&session_id).await.unwrap();
    assert_eq!(raised(&mut events), [SessionEvent::SessionEnded]);
    mgr.report_session_ended(&session_id).await.unwrap();
    assert_eq!(raised(&mut events), [], "an unknown session ends nothing");
}

/// `LogSessionActivity` raises `SessionActivity` only when the session's
/// previous activity is more than 10 s old (`SessionManager.cs:281-289`).
/// The idle time is set on the session, not slept.
#[tokio::test]
async fn session_activity_is_raised_only_past_ten_idle_seconds() {
    use ferrofin_traits::session::SessionEvent;

    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let session_id = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap()
        .id
        .unwrap();
    let mut events = mgr
        .subscribe_session_events()
        .expect("the session manager raises events");

    for (idle_secs, expected) in [(5, vec![]), (11, vec![SessionEvent::SessionActivity])] {
        active_at(
            &mgr,
            &session_id,
            Utc::now() - chrono::Duration::seconds(idle_secs),
        )
        .await;
        mgr.log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
            .await
            .unwrap();
        assert_eq!(raised(&mut events), expected, "idle {idle_secs} s");
    }
}

/// `ReportCapabilities(…, saveCapabilities: true)` raises
/// `CapabilitiesChanged` once (`SessionManager.cs:1901-1918`); an unknown
/// session fails before anything is stored and raises nothing.
#[tokio::test]
async fn reporting_capabilities_raises_capabilities_changed_once() {
    use ferrofin_traits::session::SessionEvent;

    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let session_id = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap()
        .id
        .unwrap();
    let mut events = mgr
        .subscribe_session_events()
        .expect("the session manager raises events");

    mgr.report_capabilities(&session_id, &ClientCapabilities::default())
        .await
        .unwrap();
    assert_eq!(raised(&mut events), [SessionEvent::CapabilitiesChanged]);
    mgr.report_capabilities("unknown", &ClientCapabilities::default())
        .await
        .unwrap_err();
    assert_eq!(raised(&mut events), []);
}

/// A logout ends the device's session through `ReportSessionEnded`, so the
/// `Sessions` stream hears of it like any other end.
#[tokio::test]
async fn a_logout_raises_session_ended() {
    use ferrofin_traits::session::SessionEvent;

    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "alice").await;
    set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();
    let token = sign_in(&mgr, user_id, "dev-1").await;
    let mut events = mgr
        .subscribe_session_events()
        .expect("the session manager raises events");

    mgr.logout(&token).await.unwrap();
    assert_eq!(raised(&mut events), [SessionEvent::SessionEnded]);
}

/// The idle check stops a silent playback through `OnPlaybackStopped`, so the
/// `Sessions` stream hears `PlaybackStopped` as for a client's own stop.
#[tokio::test]
async fn an_idle_playback_stop_raises_playback_stopped() {
    use ferrofin_traits::session::SessionEvent;

    let db = test_db().await;
    let mgr = manager(&db);
    let (session_id, _, _) = playing_session(&db, &mgr, "dev-idle", Some(1), false).await;
    let now = Utc::now();
    checked_in_at(&mgr, &session_id, now - chrono::Duration::seconds(301)).await;
    let mut events = mgr
        .subscribe_session_events()
        .expect("the session manager raises events");

    mgr.check_for_idle_playback(now).await;
    assert_eq!(raised(&mut events), [SessionEvent::PlaybackStopped]);
}

/// A [`UserDataManager`](ferrofin_traits::library::UserDataManager) decorator
/// that counts the DTO reads the push path makes, delegating the rest to the
/// real manager.
struct CountingUserData {
    inner: Arc<dyn ferrofin_traits::library::UserDataManager>,
    dto_reads: std::sync::atomic::AtomicUsize,
    play_state_writes: std::sync::atomic::AtomicUsize,
}

impl CountingUserData {
    fn new(inner: Arc<dyn ferrofin_traits::library::UserDataManager>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            dto_reads: std::sync::atomic::AtomicUsize::new(0),
            play_state_writes: std::sync::atomic::AtomicUsize::new(0),
        })
    }
    fn dto_reads(&self) -> usize {
        self.dto_reads.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn play_state_writes(&self) -> usize {
        self.play_state_writes
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl ferrofin_traits::library::UserDataManager for CountingUserData {
    async fn save_user_data(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        user_data: &ferrofin_model::dto::UpdateUserItemDataDto,
    ) -> Result<(), ServiceError> {
        self.inner.save_user_data(user_id, item_id, user_data).await
    }
    async fn get_user_data_dto(
        &self,
        item_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<ferrofin_model::dto::UserItemDataDto>, ServiceError> {
        self.dto_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.get_user_data_dto(item_id, user_id).await
    }
    async fn get_user_data_batch(
        &self,
        item_ids: &[Uuid],
        user_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, ferrofin_model::dto::UserItemDataDto>, ServiceError>
    {
        self.inner.get_user_data_batch(item_ids, user_id).await
    }
    async fn update_play_state(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        reported_position_ticks: Option<i64>,
    ) -> Result<bool, ServiceError> {
        self.play_state_writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner
            .update_play_state(user_id, item_id, reported_position_ticks)
            .await
    }
    async fn update_play_progress(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        reported_position_ticks: Option<i64>,
        streams: ferrofin_traits::library::ReportedStreams,
    ) -> Result<bool, ServiceError> {
        self.play_state_writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner
            .update_play_progress(user_id, item_id, reported_position_ticks, streams)
            .await
    }
    async fn mark_played(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        date_played: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<ferrofin_model::dto::UserItemDataDto, ServiceError> {
        self.inner.mark_played(user_id, item_id, date_played).await
    }
    async fn mark_unplayed(
        &self,
        user_id: Uuid,
        item_id: Uuid,
    ) -> Result<ferrofin_model::dto::UserItemDataDto, ServiceError> {
        self.inner.mark_unplayed(user_id, item_id).await
    }
    async fn reset_playback_stream_selections(
        &self,
        user_id: Uuid,
        item_id: Uuid,
    ) -> Result<(), ServiceError> {
        self.inner
            .reset_playback_stream_selections(user_id, item_id)
            .await
    }
}

/// Builds a session manager whose user-data manager is the counting decorator.
fn manager_counting(
    db: &Database,
    user_data: Arc<CountingUserData>,
) -> Arc<FerrofinSessionManager> {
    let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
        Arc::new(ItemTypeLookup::new());
    let library = Arc::new(FerrofinLibraryManager::new(
        Arc::new(FerrofinItemRepository::new(db.clone(), lookup)),
        Arc::new(FerrofinItemCountService::new(db.clone())),
        Arc::new(FerrofinItemPersistenceService::new(db.clone())),
        Arc::new(FerrofinPeopleRepository::new(db.clone())),
    ));
    Arc::new(FerrofinSessionManager::new(
        Arc::new(FerrofinUserManager::new(db.clone())),
        Arc::new(FerrofinDeviceManager::new(db.clone())),
        user_data,
        library,
        Arc::new(UnusedDtoService),
        Arc::new(FerrofinEventManager::new()),
        db.clone(),
        "server-1".to_owned(),
    ))
}

// A progress report persists play state and pays no `UserData` read for a
// push, with or without a session listening: progress is the hottest write in
// the server, and upstream announces no progress save.
#[tokio::test]
async fn progress_reports_pay_no_read_for_a_push() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::PlaybackProgressInfo;

    let db = test_db().await;
    let config: Arc<dyn ServerConfigurationManager> = Arc::new(FixedConfig {
        config: default_server_configuration(),
    });
    let counting =
        CountingUserData::new(Arc::new(FerrofinUserDataManager::new(db.clone(), config)));
    let (mgr, bus) = with_bus(&manager_counting(&db, counting.clone()));

    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "solo").await;
    let item_id = Uuid::new_v4();
    crate::test_support::seed_item(&db, item_id, BaseItemKind::Movie).await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-solo", "TV", "e", Some(&user))
        .await
        .unwrap();
    let info = PlaybackProgressInfo {
        session_id: session.id.clone(),
        item_id,
        position_ticks: Some(1000),
        ..PlaybackProgressInfo::default()
    };

    mgr.on_playback_progress(&info, false).await.unwrap();
    assert_eq!(counting.play_state_writes(), 1, "the write still happens");
    assert_eq!(counting.dto_reads(), 0);

    // A socket on that same session changes nothing.
    let pushes = listen(bus.as_ref(), session.id.as_deref().unwrap());
    mgr.on_playback_progress(&info, false).await.unwrap();
    assert_eq!(counting.play_state_writes(), 2);
    assert_eq!(counting.dto_reads(), 0);
    assert!(pushes.lock().unwrap().is_empty());
}

/// "Remember audio/subtitle selections": a progress report saves the tracks
/// the user picked, so the next play of the item starts on them
/// (`OnPlaybackProgress` → `UpdatePlaybackSettings`, v12.2
/// SessionManager.cs:971-1055, with jellyfin#16501, #16769 and #17044):
/// - a reported index is saved while its setting is on;
/// - a report carrying no index keeps the saved one;
/// - a report with no position but a new index still saves it;
/// - with a setting off, a stored index is cleared, and a reported index of
///   that kind resets both of the user's remembered tracks for the item.
#[tokio::test]
async fn progress_remembers_the_reported_audio_and_subtitle_tracks() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::PlaybackProgressInfo;

    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "linguist").await;
    let item_id = Uuid::new_v4();
    crate::test_support::seed_item(&db, item_id, BaseItemKind::Movie).await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-tracks", "TV", "e", Some(&user))
        .await
        .unwrap();
    let report =
        |position: Option<i64>, audio: Option<i32>, subtitle: Option<i32>| PlaybackProgressInfo {
            session_id: session.id.clone(),
            item_id,
            position_ticks: position,
            audio_stream_index: audio,
            subtitle_stream_index: subtitle,
            ..PlaybackProgressInfo::default()
        };
    // The remembered tracks as playback reads them back
    // (`GetUserData(user, item)`'s `AudioStreamIndex`/`SubtitleStreamIndex`).
    let remembered = || {
        let db = db.clone();
        async move {
            use ferrofin_traits::library::UserDataManager as _;
            let config: Arc<dyn ServerConfigurationManager> = Arc::new(FixedConfig {
                config: default_server_configuration(),
            });
            FerrofinUserDataManager::new(db, config)
                .get_stream_default_data(item_id, user_id)
                .await
                .expect("remembered tracks")
        }
    };
    let set_remember = |audio: bool, subtitles: bool| {
        let db = db.clone();
        async move {
            let users = FerrofinUserManager::new(db);
            let mut row = users.get_user_by_id(user_id).await.unwrap().unwrap();
            row.remember_audio_selections = audio;
            row.remember_subtitle_selections = subtitles;
            users.update_user(&row).await.unwrap();
        }
    };

    mgr.on_playback_progress(&report(Some(1000), Some(2), Some(3)), false)
        .await
        .unwrap();
    assert_eq!(remembered().await, (Some(2), Some(3)), "both saved");

    mgr.on_playback_progress(&report(Some(2000), None, None), false)
        .await
        .unwrap();
    assert_eq!(
        remembered().await,
        (Some(2), Some(3)),
        "no index keeps them"
    );

    mgr.on_playback_progress(&report(None, Some(4), None), false)
        .await
        .unwrap();
    assert_eq!(
        remembered().await,
        (Some(4), Some(3)),
        "saved without a position"
    );

    set_remember(false, true).await;
    mgr.on_playback_progress(&report(Some(3000), None, None), false)
        .await
        .unwrap();
    assert_eq!(
        remembered().await,
        (None, Some(3)),
        "audio off clears audio"
    );

    mgr.on_playback_progress(&report(Some(4000), Some(1), Some(5)), false)
        .await
        .unwrap();
    assert_eq!(
        remembered().await,
        (None, None),
        "an audio index with audio off resets both, as upstream"
    );
}

/// A media-source manager that holds the live streams a test opened and
/// records every `close_live_stream` id. A listing's `NowPlayingItem` build
/// also looks up its media source, which finds none here.
struct RecordingMediaSources {
    /// The consumers of each open stream, by its lower-cased id.
    open: Mutex<HashMap<String, usize>>,
    closed: Mutex<Vec<String>>,
}

impl RecordingMediaSources {
    /// Holds one consumer of a stream for each time `ids` names it.
    fn opened(ids: &[&str]) -> Arc<Self> {
        let mut open = HashMap::new();
        for id in ids {
            *open.entry(id.to_ascii_lowercase()).or_default() += 1;
        }
        Arc::new(Self {
            open: Mutex::new(open),
            closed: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl ferrofin_traits::library::MediaSourceManager for RecordingMediaSources {
    async fn get_media_streams(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaStream>, ServiceError> {
        unreachable!("not reached from the session manager")
    }
    async fn get_media_attachments(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaAttachment>, ServiceError> {
        unreachable!("not reached from the session manager")
    }
    async fn get_playback_media_sources(
        &self,
        _item_id: Uuid,
        _user_id: Uuid,
        _allow_media_probe: bool,
        _enable_path_substitution: bool,
    ) -> Result<Vec<ferrofin_model::dto::MediaSourceInfo>, ServiceError> {
        unreachable!("not reached from the session manager")
    }
    async fn get_static_media_sources(
        &self,
        _item_id: Uuid,
        _enable_path_substitution: bool,
        _user_id: Option<Uuid>,
    ) -> Result<Vec<ferrofin_model::dto::MediaSourceInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn open_live_stream(
        &self,
        _request: &ferrofin_model::media_info::LiveStreamRequest,
    ) -> Result<ferrofin_model::dto::MediaSourceInfo, ServiceError> {
        unreachable!("not reached from the session manager")
    }
    async fn get_live_stream(
        &self,
        id: &str,
    ) -> Result<ferrofin_model::dto::MediaSourceInfo, ServiceError> {
        let open = self.open.lock().expect("open mutex");
        open.get(&id.to_ascii_lowercase())
            .map(|_| ferrofin_model::dto::MediaSourceInfo::default())
            .ok_or_else(|| ServiceError::NotFound(format!("live stream {id}")))
    }
    async fn close_live_stream(&self, id: &str) -> Result<(), ServiceError> {
        let mut open = self.open.lock().expect("open mutex");
        let key = id.to_ascii_lowercase();
        if let Some(consumers) = open.get_mut(&key) {
            *consumers -= 1;
            if *consumers == 0 {
                open.remove(&key);
            }
        }
        self.closed
            .lock()
            .expect("closed mutex")
            .push(id.to_owned());
        Ok(())
    }
}

/// A stopped playback closes the live stream it names (C# `OnPlaybackStopped` →
/// `CloseLiveStreamIfNeededAsync`). Without it the media source manager's
/// open-stream table only ever shrinks on an explicit `/LiveStreams/Close`, so a
/// client that stops playing and goes away leaks its `MediaSourceInfo` forever.
#[tokio::test]
async fn stopping_playback_closes_the_reported_live_stream() {
    use ferrofin_model::session::PlaybackStopInfo;

    let db = test_db().await;
    let sources = RecordingMediaSources::opened(&["live-42", "live-42"]);
    let mgr = Arc::new(
        Arc::try_unwrap(manager(&db))
            .expect("sole owner")
            .with_media_sources(
                Arc::clone(&sources) as Arc<dyn ferrofin_traits::library::MediaSourceManager>
            ),
    );
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-live", "TV", "e", Some(&user))
        .await
        .unwrap();

    // No live stream named: nothing to close.
    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: session.id.clone(),
        item_id: Uuid::nil(),
        ..PlaybackStopInfo::default()
    })
    .await
    .unwrap();
    assert!(
        sources.closed.lock().expect("closed mutex").is_empty(),
        "a report without a live stream id closes nothing"
    );

    // A stream no session registered (its start and progress reports did not
    // name it) is closed by the stop that does: upstream's
    // `_activeLiveStreamSessions` has no entry for it, and the `else` branch
    // sets `liveStreamNeedsToBeClosed`.
    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: session.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some("never-started".to_owned()),
        ..PlaybackStopInfo::default()
    })
    .await
    .unwrap();
    assert_eq!(
        *sources.closed.lock().expect("closed mutex"),
        vec!["never-started".to_owned()],
        "an unregistered live stream is closed once"
    );

    // Playback start registers the holder; the stop then releases it. A second
    // viewer holds the same stream, so its entry outlives this viewer's.
    let other = mgr
        .log_session_activity("Web", "1.0", "dev-live-2", "TV 2", "e", Some(&user))
        .await
        .unwrap();
    for (holder, play) in [(&session, "play-42"), (&other, "play-other")] {
        mgr.on_playback_start(&ferrofin_model::session::PlaybackStartInfo {
            session_id: holder.id.clone(),
            item_id: Uuid::nil(),
            live_stream_id: Some("live-42".to_owned()),
            play_session_id: Some(play.to_owned()),
            ..ferrofin_model::session::PlaybackStartInfo::default()
        })
        .await
        .unwrap();
    }
    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: session.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some("live-42".to_owned()),
        ..PlaybackStopInfo::default()
    })
    .await
    .unwrap();
    assert_eq!(
        *sources.closed.lock().expect("closed mutex"),
        vec!["never-started".to_owned(), "live-42".to_owned()],
        "the reported live stream is closed exactly once"
    );

    // The same viewer under its OTHER id (the play session) must not release a
    // second consumer while the stream still has a holder — that is what would
    // tear the tuner out from under the other viewer of the same channel.
    mgr.close_live_stream_if_needed("live-42", "play-42")
        .await
        .unwrap();
    assert_eq!(
        sources.closed.lock().expect("closed mutex").len(),
        2,
        "one viewer releases once, however many of its ids report"
    );
}

/// A release for a live stream no session registered closes it (C#
/// `CloseLiveStreamIfNeededAsync`'s `else { liveStreamNeedsToBeClosed = true; }`,
/// from jellyfin#17178 in 12.0-rc2). This is the transcode teardown of a
/// vanished client whose play-state reports never named the stream: the
/// releaser passes the job's play-session id, or nothing when the job has none.
/// Without the close the tuner stays open until a restart.
#[tokio::test]
async fn a_live_stream_no_session_registered_is_closed() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let db = test_db().await;
        let sources = RecordingMediaSources::opened(&[]);
        let mgr = manager_recording_releases(&db, &sources);

        mgr.close_live_stream_if_needed("live-job", "play-job")
            .await
            .unwrap();
        assert_eq!(
            *sources.closed.lock().expect("closed mutex"),
            vec!["live-job".to_owned()],
            "a teardown release of an unregistered stream closes it once"
        );

        mgr.close_live_stream_if_needed("live-job2", "")
            .await
            .unwrap();
        assert_eq!(
            *sources.closed.lock().expect("closed mutex"),
            vec!["live-job".to_owned(), "live-job2".to_owned()],
            "a job without a play session closes its unregistered stream once"
        );
    })
    .await
    .expect("the test finished in time");
}

/// The case the holder map guards: a stream registered by one viewer is not
/// closed by a release under an id that is not among its holders (C#
/// `activeSessionMappings.TryRemove` fails, so `liveStreamNeedsToBeClosed`
/// stays false). The holder's own release still closes it.
#[tokio::test]
async fn a_release_by_a_stranger_does_not_close_a_registered_stream() {
    use ferrofin_model::session::{PlaybackStartInfo, PlaybackStopInfo};

    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let db = test_db().await;
        let sources = RecordingMediaSources::opened(&["shared"]);
        let mgr = manager_recording_releases(&db, &sources);
        let user = seed_named_user(&db, Uuid::new_v4(), "bob").await;
        let bob = mgr
            .log_session_activity("Web", "1.0", "dev-bob", "TV", "e", Some(&user))
            .await
            .unwrap();
        mgr.on_playback_start(&PlaybackStartInfo {
            session_id: bob.id.clone(),
            item_id: Uuid::nil(),
            live_stream_id: Some("shared".to_owned()),
            play_session_id: Some("play-bob".to_owned()),
            ..PlaybackStartInfo::default()
        })
        .await
        .unwrap();

        mgr.close_live_stream_if_needed("shared", "stranger")
            .await
            .unwrap();
        assert!(
            sources.closed.lock().expect("closed mutex").is_empty(),
            "a release by an id that holds nothing closes nothing"
        );

        mgr.on_playback_stopped(&PlaybackStopInfo {
            session_id: bob.id.clone(),
            item_id: Uuid::nil(),
            live_stream_id: Some("shared".to_owned()),
            ..PlaybackStopInfo::default()
        })
        .await
        .unwrap();
        assert_eq!(
            *sources.closed.lock().expect("closed mutex"),
            vec!["shared".to_owned()],
            "the holder's own stop closes it"
        );
    })
    .await
    .expect("the test finished in time");
}

/// Two viewers of one channel: the first to stop must not close the stream the
/// second is still watching. Each viewer is registered under its own session and
/// play-session ids, and only its own release counts.
#[tokio::test]
async fn one_viewer_stopping_does_not_release_another_viewers_stream() {
    use ferrofin_model::session::{PlaybackStartInfo, PlaybackStopInfo};

    let db = test_db().await;
    let sources = RecordingMediaSources::opened(&["shared", "shared"]);
    let mgr = Arc::new(
        Arc::try_unwrap(manager(&db))
            .expect("sole owner")
            .with_media_sources(
                Arc::clone(&sources) as Arc<dyn ferrofin_traits::library::MediaSourceManager>
            ),
    );
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let alice = mgr
        .log_session_activity("Web", "1.0", "dev-a", "TV A", "e", Some(&user))
        .await
        .unwrap();
    let bob = mgr
        .log_session_activity("Web", "1.0", "dev-b", "TV B", "e", Some(&user))
        .await
        .unwrap();

    for (session, play) in [(&alice, "play-a"), (&bob, "play-b")] {
        mgr.on_playback_start(&PlaybackStartInfo {
            session_id: session.id.clone(),
            item_id: Uuid::nil(),
            live_stream_id: Some("shared".to_owned()),
            play_session_id: Some(play.to_owned()),
            ..PlaybackStartInfo::default()
        })
        .await
        .unwrap();
    }

    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: alice.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some("shared".to_owned()),
        ..PlaybackStopInfo::default()
    })
    .await
    .unwrap();
    // One release for Alice — the consumer count still covers Bob, and it is
    // `MediaSourceManager::close_live_stream` that decides the tuner's fate.
    assert_eq!(sources.closed.lock().expect("closed mutex").len(), 1);

    // Alice reporting again (a duplicate stop, or an explicit /LiveStreams/Close)
    // must not release a second time.
    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: alice.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some("shared".to_owned()),
        ..PlaybackStopInfo::default()
    })
    .await
    .unwrap();
    assert_eq!(sources.closed.lock().expect("closed mutex").len(), 1);

    // Bob's own stop is his to make.
    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: bob.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some("shared".to_owned()),
        ..PlaybackStopInfo::default()
    })
    .await
    .unwrap();
    assert_eq!(sources.closed.lock().expect("closed mutex").len(), 2);
}

/// A manager whose live-stream releases `sources` records.
fn manager_recording_releases(
    db: &Database,
    sources: &Arc<RecordingMediaSources>,
) -> Arc<FerrofinSessionManager> {
    Arc::new(
        Arc::try_unwrap(manager(db))
            .expect("sole owner")
            .with_media_sources(
                Arc::clone(sources) as Arc<dyn ferrofin_traits::library::MediaSourceManager>
            ),
    )
}

/// C# `OnPlaybackStopped` resolves the reported item with `GetNowPlayingItem`,
/// which is null for an id the library no longer has (a channel a guide
/// refresh dropped mid-play, an item deleted while it played). Nothing is
/// saved for it, but the live stream is still released and the stop succeeds.
#[tokio::test]
async fn a_stop_for_an_item_the_library_no_longer_has_still_releases_the_live_stream() {
    use ferrofin_model::session::{PlaybackStartInfo, PlaybackStopInfo};

    let db = test_db().await;
    let sources = RecordingMediaSources::opened(&["live-gone"]);
    let mgr = manager_recording_releases(&db, &sources);
    let user = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-gone", "TV", "e", Some(&user))
        .await
        .unwrap();
    let gone = Uuid::new_v4();
    crate::test_support::seed_item(&db, gone, ferrofin_model::data::BaseItemKind::Movie).await;
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: session.id.clone(),
        item_id: gone,
        live_stream_id: Some("live-gone".to_owned()),
        play_session_id: Some("play-gone".to_owned()),
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();
    // The row goes while it plays.
    crate::FerrofinItemPersistenceService::new(db.clone())
        .delete_items(&[gone])
        .await
        .unwrap();

    let stopped = mgr
        .on_playback_stopped(&PlaybackStopInfo {
            session_id: session.id.clone(),
            item_id: gone,
            live_stream_id: Some("live-gone".to_owned()),
            position_ticks: Some(1000),
            ..PlaybackStopInfo::default()
        })
        .await;
    assert!(stopped.is_ok(), "{stopped:?}");
    assert_eq!(
        *sources.closed.lock().expect("closed mutex"),
        vec!["live-gone".to_owned()]
    );
}

/// A stop whose save fails (here the session's user was deleted mid-play, where
/// C# `GetUsers` throws) still releases the live stream and publishes, then
/// returns the error. Upstream skips the release then, which leaks the tuner.
#[tokio::test]
async fn a_stop_whose_save_fails_still_releases_the_live_stream_and_returns_the_error() {
    use ferrofin_model::session::{PlaybackStartInfo, PlaybackStopInfo};

    let db = test_db().await;
    let sources = RecordingMediaSources::opened(&["live-err"]);
    let mgr = manager_recording_releases(&db, &sources);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "leaving").await;
    // The last user cannot be deleted.
    seed_named_user(&db, Uuid::new_v4(), "staying").await;
    let item = Uuid::new_v4();
    crate::test_support::seed_item(&db, item, ferrofin_model::data::BaseItemKind::Movie).await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-err", "TV", "e", Some(&user))
        .await
        .unwrap();
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: session.id.clone(),
        item_id: item,
        live_stream_id: Some("live-err".to_owned()),
        play_session_id: Some("play-err".to_owned()),
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();
    FerrofinUserManager::new(db.clone())
        .delete_user(user_id)
        .await
        .unwrap();

    let stopped = mgr
        .on_playback_stopped(&PlaybackStopInfo {
            session_id: session.id.clone(),
            item_id: item,
            live_stream_id: Some("live-err".to_owned()),
            position_ticks: Some(1000),
            ..PlaybackStopInfo::default()
        })
        .await;
    assert!(
        matches!(stopped, Err(ServiceError::NotFound(_))),
        "{stopped:?}"
    );
    assert_eq!(
        *sources.closed.lock().expect("closed mutex"),
        vec!["live-err".to_owned()],
        "the live stream is released before the error is returned"
    );
}

/// C# `OnPlaybackStart` and `OnPlaybackProgress` guard their per-user save the
/// same way (`if (libraryItem is not null)`): a report for an item the library
/// does not have succeeds and saves nothing.
#[tokio::test]
async fn start_and_progress_for_an_item_the_library_does_not_have_save_nothing() {
    use ferrofin_model::session::{PlaybackProgressInfo, PlaybackStartInfo};
    use ferrofin_traits::library::UserDataManager as _;

    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "viewer").await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-none", "TV", "e", Some(&user))
        .await
        .unwrap();
    let unknown = Uuid::new_v4();

    let started = mgr
        .on_playback_start(&PlaybackStartInfo {
            session_id: session.id.clone(),
            item_id: unknown,
            ..PlaybackStartInfo::default()
        })
        .await;
    assert!(started.is_ok(), "{started:?}");
    let progressed = mgr
        .on_playback_progress(
            &PlaybackProgressInfo {
                session_id: session.id.clone(),
                item_id: unknown,
                position_ticks: Some(1000),
                ..PlaybackProgressInfo::default()
            },
            false,
        )
        .await;
    assert!(progressed.is_ok(), "{progressed:?}");
    let user_data = FerrofinUserDataManager::new(
        db.clone(),
        Arc::new(FixedConfig {
            config: default_server_configuration(),
        }),
    );
    // An item without a stored row reads as the empty row.
    let data = user_data
        .get_user_data_dto(unknown, user_id)
        .await
        .unwrap()
        .expect("the empty row");
    assert_eq!(
        (
            data.play_count,
            data.playback_position_ticks,
            data.last_played_date
        ),
        (0, 0, None),
        "nothing was saved"
    );
}

/// A report's own `Item` changes what the session shows, not what is saved: a
/// library item reported with one still saves the user's start and progress
/// (C# `if (libraryItem is not null)`), whether the progress carries the
/// `Item` again or not, and one the library does not have saves nothing
/// (gl-1062).
#[tokio::test]
async fn a_library_item_reported_with_its_own_item_still_saves_progress() {
    use ferrofin_model::session::{PlaybackProgressInfo, PlaybackStartInfo};
    use ferrofin_traits::library::UserDataManager as _;

    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "viewer").await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-own-item", "TV", "e", Some(&user))
        .await
        .unwrap();
    let item = Uuid::new_v4();
    crate::test_support::seed_named_item(&db, item, BaseItemKind::Movie, "Film").await;
    // An hour long, so ten and twenty minutes in are resume points.
    let library = library_manager(&db);
    let mut row = library.get_item_by_id(item).await.unwrap().expect("row");
    row.run_time_ticks = Some(36_000_000_000);
    library.update_items(&[row], None).await.unwrap();
    let report = |position_ticks, with_item: bool| PlaybackProgressInfo {
        session_id: session.id.clone(),
        item_id: item,
        position_ticks: Some(position_ticks),
        item: with_item.then(|| BaseItemDto {
            id: item,
            name: Some("Client Title".to_owned()),
            ..BaseItemDto::default()
        }),
        ..PlaybackStartInfo::default()
    };
    let user_data = FerrofinUserDataManager::new(
        db.clone(),
        Arc::new(FixedConfig {
            config: default_server_configuration(),
        }),
    );

    mgr.on_playback_start(&report(0, true)).await.unwrap();
    for (position_ticks, with_item) in [(6_000_000_000, true), (12_000_000_000, false)] {
        mgr.on_playback_progress(&report(position_ticks, with_item), false)
            .await
            .unwrap();
        let data = user_data
            .get_user_data_dto(item, user_id)
            .await
            .unwrap()
            .expect("row");
        assert_eq!(
            (data.play_count, data.playback_position_ticks),
            (1, position_ticks)
        );
    }

    // An `Item` reported for an id the library does not have saves nothing.
    let unknown = Uuid::new_v4();
    let unknown_report = PlaybackProgressInfo {
        item_id: unknown,
        ..report(6_000_000_000, true)
    };
    mgr.on_playback_start(&unknown_report).await.unwrap();
    mgr.on_playback_progress(&unknown_report, false)
        .await
        .unwrap();
    let data = user_data
        .get_user_data_dto(unknown, user_id)
        .await
        .unwrap()
        .expect("the empty row");
    assert_eq!(
        (
            data.play_count,
            data.playback_position_ticks,
            data.last_played_date
        ),
        (0, 0, None),
        "nothing was saved"
    );
}

/// C# `OnPlaybackStopped` refuses a negative position (stalled clients report
/// one): it releases the live stream first, so no tuner leaks, then throws
/// before anything is saved. The resume point the last progress report left
/// stays.
#[tokio::test]
async fn a_stop_at_a_negative_position_releases_the_live_stream_and_keeps_the_resume_point() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::{PlaybackProgressInfo, PlaybackStartInfo, PlaybackStopInfo};
    use ferrofin_traits::library::UserDataManager as _;

    let db = test_db().await;
    let sources = RecordingMediaSources::opened(&["live-neg"]);
    let mgr = manager_recording_releases(&db, &sources);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "viewer").await;
    let item = Uuid::new_v4();
    crate::test_support::seed_item(&db, item, BaseItemKind::Movie).await;
    let mut row = crate::test_support::fetch_item(&db, item).await;
    row.run_time_ticks = Some(72_000_000_000);
    crate::test_support::save_item(&db, &row).await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-neg", "TV", "e", Some(&user))
        .await
        .unwrap();
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: session.id.clone(),
        item_id: item,
        live_stream_id: Some("live-neg".to_owned()),
        play_session_id: Some("play-neg".to_owned()),
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();
    let halfway = 36_000_000_000;
    mgr.on_playback_progress(
        &PlaybackProgressInfo {
            session_id: session.id.clone(),
            item_id: item,
            position_ticks: Some(halfway),
            ..PlaybackProgressInfo::default()
        },
        false,
    )
    .await
    .unwrap();

    let stopped = mgr
        .on_playback_stopped(&PlaybackStopInfo {
            session_id: session.id.clone(),
            item_id: item,
            live_stream_id: Some("live-neg".to_owned()),
            position_ticks: Some(-1),
            ..PlaybackStopInfo::default()
        })
        .await;
    assert!(
        matches!(stopped, Err(ServiceError::InvalidInput(_))),
        "{stopped:?}"
    );
    assert_eq!(
        *sources.closed.lock().expect("closed mutex"),
        vec!["live-neg".to_owned()],
        "the live stream is released before the stop is refused"
    );
    // Refused before `RemoveNowPlayingItem`: only automatic progress stopped.
    let snapshot = mgr
        .get_session_snapshot(session.id.as_deref().expect("session id"))
        .await
        .unwrap();
    assert_eq!(
        (
            snapshot.now_playing_item_id,
            snapshot.automatic_progress.is_some()
        ),
        (Some(item), false)
    );
    let user_data = FerrofinUserDataManager::new(
        db.clone(),
        Arc::new(FixedConfig {
            config: default_server_configuration(),
        }),
    );
    let resume = user_data
        .get_user_data_dto(item, user_id)
        .await
        .unwrap()
        .map_or(0, |data| data.playback_position_ticks);
    assert_eq!(resume, halfway, "nothing is saved for a refused stop");
}

/// C# `CloseIfNeededAsync`: when a session's last socket closes, the live
/// stream it was playing (`PlayState.LiveStreamId`) is released before the
/// session ends, so a client that vanishes without a stop does not hold its
/// tuner until a restart.
#[tokio::test]
async fn the_last_socket_closing_releases_the_sessions_live_stream() {
    use ferrofin_model::session::PlaybackStartInfo;

    let db = test_db().await;
    let sources = RecordingMediaSources::opened(&["live-vanish"]);
    let mgr = manager_recording_releases(&db, &sources);
    let user = seed_named_user(&db, Uuid::new_v4(), "vanishing").await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-vanish", "TV", "e", Some(&user))
        .await
        .unwrap();
    let session_id = session.id.clone().expect("session id");
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: session.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some("live-vanish".to_owned()),
        play_session_id: Some("play-vanish".to_owned()),
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();

    mgr.close_if_needed(&session_id).await.unwrap();
    assert_eq!(
        *sources.closed.lock().expect("closed mutex"),
        vec!["live-vanish".to_owned()]
    );
    assert!(
        mgr.get_session_snapshot(&session_id).await.is_err(),
        "the session ended"
    );
}

/// What the last socket closing does not release: a stream a stop already
/// released (the session's play state no longer names it), and nothing at
/// all for a logout (C# `ReportSessionEnded`, which only ends the session).
#[tokio::test]
async fn a_logout_or_an_already_stopped_stream_is_not_released_on_session_end() {
    use ferrofin_model::session::{PlaybackStartInfo, PlaybackStopInfo};

    let db = test_db().await;
    let sources = RecordingMediaSources::opened(&["live-out", "live-stop"]);
    let mgr = manager_recording_releases(&db, &sources);
    let user = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let start = |session: &SessionInfoDto, stream: &str| PlaybackStartInfo {
        session_id: session.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some(stream.to_owned()),
        play_session_id: Some(format!("play-{stream}")),
        ..PlaybackStartInfo::default()
    };

    let logged_out = mgr
        .log_session_activity("Web", "1.0", "dev-out", "TV", "e", Some(&user))
        .await
        .unwrap();
    mgr.on_playback_start(&start(&logged_out, "live-out"))
        .await
        .unwrap();
    mgr.report_session_ended(logged_out.id.as_deref().expect("id"))
        .await
        .unwrap();
    if ferrofin_db::test_support::is_sqlite(&db) {
        assert!(
            sources.closed.lock().expect("closed mutex").is_empty(),
            "SQLite keeps the single-process logout behaviour: releases nothing"
        );
    } else {
        assert_eq!(
            *sources.closed.lock().expect("closed mutex"),
            vec!["live-out".to_owned()],
            "on PostgreSQL deleting the last viewer releases its stream"
        );
    }

    let stopped = mgr
        .log_session_activity("Web", "1.0", "dev-stop", "TV", "e", Some(&user))
        .await
        .unwrap();
    mgr.on_playback_start(&start(&stopped, "live-stop"))
        .await
        .unwrap();
    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: stopped.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some("live-stop".to_owned()),
        ..PlaybackStopInfo::default()
    })
    .await
    .unwrap();
    assert_eq!(
        mgr.get_session_snapshot(stopped.id.as_deref().expect("id"))
            .await
            .unwrap()
            .play_state
            .live_stream_id,
        None,
        "a stop clears the session's live stream (C# `RemoveNowPlayingItem`)"
    );
    mgr.close_if_needed(stopped.id.as_deref().expect("id"))
        .await
        .unwrap();
    let expected = if ferrofin_db::test_support::is_sqlite(&db) {
        vec!["live-stop".to_owned()]
    } else {
        vec!["live-out".to_owned(), "live-stop".to_owned()]
    };
    assert_eq!(
        *sources.closed.lock().expect("closed mutex"),
        expected,
        "each viewer's stream is released once"
    );
}

/// The session's live stream is what the latest report names (C#
/// `PlayState.LiveStreamId = info.LiveStreamId`), so a progress report
/// without one clears it. A stop refused for its negative position releases
/// the stream and keeps the play state, so the socket closing afterwards
/// releases it again: the refused stop emptied the stream's holders, and C#
/// `CloseLiveStreamIfNeededAsync` closes a stream with no holder entry. The
/// second close finds no consumer left unless an unregistered viewer shares it.
#[tokio::test]
async fn the_sessions_live_stream_follows_the_reports() {
    use ferrofin_model::session::{PlaybackProgressInfo, PlaybackStartInfo, PlaybackStopInfo};

    let db = test_db().await;
    let sources = RecordingMediaSources::opened(&["live-follow"]);
    let mgr = manager_recording_releases(&db, &sources);
    let user = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-follow", "TV", "e", Some(&user))
        .await
        .unwrap();
    let session_id = session.id.clone().expect("session id");
    let stream = |mgr: &Arc<FerrofinSessionManager>| {
        let mgr = Arc::clone(mgr);
        let session_id = session_id.clone();
        async move {
            mgr.get_session_snapshot(&session_id)
                .await
                .unwrap()
                .play_state
                .live_stream_id
        }
    };
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: session.id.clone(),
        item_id: Uuid::nil(),
        live_stream_id: Some("live-follow".to_owned()),
        play_session_id: Some("play-follow".to_owned()),
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();
    assert_eq!(stream(&mgr).await.as_deref(), Some("live-follow"));
    mgr.on_playback_progress(
        &PlaybackProgressInfo {
            session_id: session.id.clone(),
            item_id: Uuid::nil(),
            ..PlaybackProgressInfo::default()
        },
        false,
    )
    .await
    .unwrap();
    assert_eq!(stream(&mgr).await, None, "a report without one clears it");

    mgr.on_playback_progress(
        &PlaybackProgressInfo {
            session_id: session.id.clone(),
            item_id: Uuid::nil(),
            live_stream_id: Some("live-follow".to_owned()),
            ..PlaybackProgressInfo::default()
        },
        false,
    )
    .await
    .unwrap();
    let refused = mgr
        .on_playback_stopped(&PlaybackStopInfo {
            session_id: session.id.clone(),
            item_id: Uuid::nil(),
            live_stream_id: Some("live-follow".to_owned()),
            position_ticks: Some(-1),
            ..PlaybackStopInfo::default()
        })
        .await;
    assert!(matches!(refused, Err(ServiceError::InvalidInput(_))));
    mgr.close_if_needed(&session_id).await.unwrap();
    assert_eq!(
        *sources.closed.lock().expect("closed mutex"),
        vec!["live-follow".to_owned(), "live-follow".to_owned()],
        "released by the refused stop, then by the socket closing, as upstream"
    );
}

/// A session recreated after its previous one ended (the socket closed, or an
/// explicit logout) inherits the device's last reported capabilities — C#
/// `OnSessionStarted` → `ReportCapabilities(info, _deviceManager.GetCapabilities
/// (deviceId), saveCapabilities: false)`. This is what makes ending a session on
/// socket close safe: the client stays remote-controllable without having to
/// re-post `/Sessions/Capabilities/Full`, and it is why ending a session, the
/// idle sweep's included, keeps the device manager's capabilities entry.
#[tokio::test]
async fn a_recreated_session_inherits_the_devices_capabilities() {
    use ferrofin_traits::session::SessionEvent;

    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    let dto = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    let session_id = dto.id.clone().unwrap();
    assert!(
        !dto.supports_media_control,
        "nothing reported yet, so the first session starts with defaults"
    );

    mgr.report_capabilities(
        &session_id,
        &ClientCapabilities {
            supports_media_control: true,
            ..ClientCapabilities::default()
        },
    )
    .await
    .unwrap();

    // The socket closed: the session leaves the pool (C# `CloseIfNeededAsync`).
    mgr.report_session_ended(&session_id).await.unwrap();
    assert!(
        mgr.get_sessions(Uuid::nil(), None, None, None, true)
            .await
            .unwrap()
            .is_empty(),
        "ending the session removes it from the pool"
    );

    // The client's next request recreates it — same id, capabilities intact.
    // Inheriting them is `ReportCapabilities(…, saveCapabilities: false)`,
    // which raises no `CapabilitiesChanged`.
    let mut events = mgr
        .subscribe_session_events()
        .expect("the session manager raises events");
    let again = mgr
        .log_session_activity("Web", "1.0", "dev-1", "TV", "e", Some(&user))
        .await
        .unwrap();
    assert_eq!(again.id.as_deref(), Some(session_id.as_str()));
    assert!(
        again.supports_media_control,
        "the recreated session inherits the device's reported capabilities"
    );
    assert_eq!(
        raised(&mut events),
        [SessionEvent::SessionStarted, SessionEvent::SessionActivity]
    );
}

// ── cast play translation (C# `SendPlayCommand`) ───────────────────────────

/// A music manager returning a canned instant mix, so the `PlayInstantMix`
/// translation is testable without the real recommendation logic.
struct CannedMix {
    items: Vec<Uuid>,
}

#[async_trait]
impl ferrofin_traits::library::MusicManager for CannedMix {
    async fn get_instant_mix_from_item(
        &self,
        _item_id: Uuid,
        _user_id: Option<Uuid>,
        _dto_options: &DtoOptions,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        Ok(self
            .items
            .iter()
            .map(|id| BaseItemEntity {
                id: guid_to_db(*id),
                ..BaseItemEntity::default()
            })
            .collect())
    }
    async fn get_instant_mix_from_genres(
        &self,
        _genres: &[String],
        _user_id: Option<Uuid>,
        _dto_options: &DtoOptions,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        Ok(Vec::new())
    }
}

/// A copy of `mgr` (sharing its sessions) wired to a fresh bus, plus that bus.
fn with_bus(
    mgr: &FerrofinSessionManager,
) -> (Arc<FerrofinSessionManager>, Arc<dyn SessionMessageBus>) {
    let bus: Arc<dyn SessionMessageBus> = Arc::new(crate::FerrofinSessionMessageBus::new());
    let mgr = Arc::new(mgr.clone().with_session_bus(Arc::clone(&bus)));
    (mgr, bus)
}

/// A bus-wired manager plus that bus — the shape every cast test needs.
fn cast_manager(db: &Database) -> (Arc<FerrofinSessionManager>, Arc<dyn SessionMessageBus>) {
    with_bus(&manager(db))
}

/// Registers a sink for `session_id` on `bus`, as the `/socket` handler does,
/// returning the messages it receives.
fn listen(bus: &dyn SessionMessageBus, session_id: &str) -> Arc<Mutex<Vec<String>>> {
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&received);
    bus.register(
        session_id.to_owned(),
        Box::new(move |msg| sink.lock().unwrap().push(msg)),
    );
    received
}

/// Opens a bus-connected session for `user`, returning `(session id, its pushes)`.
async fn cast_target(
    mgr: &FerrofinSessionManager,
    bus: &dyn SessionMessageBus,
    user: &UserEntity,
    device_id: &str,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let session_id = mgr
        .log_session_activity("Web", "1.0", device_id, "TV", "e", Some(user))
        .await
        .unwrap()
        .id
        .unwrap();
    let received = listen(bus, &session_id);
    (session_id, received)
}

/// The `Data` object of the single message pushed to a cast target.
fn only_pushed_data(received: &Arc<Mutex<Vec<String>>>) -> serde_json::Value {
    let messages = received.lock().unwrap();
    assert_eq!(messages.len(), 1, "expected exactly one push: {messages:?}");
    let envelope: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
    envelope["Data"].clone()
}

/// The `ItemIds` of a pushed `Play`, as `Uuid`s.
fn pushed_item_ids(data: &serde_json::Value) -> Vec<Uuid> {
    data["ItemIds"]
        .as_array()
        .expect("ItemIds array")
        .iter()
        .map(|v| Uuid::parse_str(v.as_str().unwrap()).unwrap())
        .collect()
}

/// Records `child` as a descendant of `parent` — the row the recursive
/// (`AncestorIds`) child query joins through.
async fn seed_ancestor(db: &Database, child: Uuid, parent: Uuid) {
    // Through the production writer, so the fixture cannot drift from how the
    // scanner actually registers a descendant.
    FerrofinItemPersistenceService::new(db.clone())
        .set_ancestors(child, &[parent])
        .await
        .expect("set ancestors");
}

/// Sets an item's `SortName` through the production repository save, which
/// keeps a key the caller supplies (the scanner's path) — the fixture insert
/// leaves it NULL, which makes a `SortName` ordering assertion meaningless. Not
/// through `LibraryManager::update_items`: an edit's save re-derives the key
/// from the name, as upstream's does.
async fn set_sort_name(db: &Database, id: Uuid, sort_name: &str) {
    let mut row = library_manager(db)
        .get_item_by_id(id)
        .await
        .expect("load item")
        .expect("item present");
    row.sort_name = Some(sort_name.to_owned());
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(std::slice::from_ref(&row))
        .await
        .expect("set sort name");
}

/// Grants the playback permission `GetPlayAccess` gates every cast on.
async fn allow_playback(db: &Database, user: &UserEntity) {
    set_permission(db, &user.id, PermissionKind::EnableMediaPlayback, true)
        .await
        .unwrap();
}

/// A `PlayNow` cast of exactly these ids.
fn play_now(item_ids: Vec<Uuid>) -> ferrofin_model::session::PlayRequest {
    ferrofin_model::session::PlayRequest {
        item_ids,
        play_command: ferrofin_model::session::PlayCommand::PlayNow,
        ..ferrofin_model::session::PlayRequest::default()
    }
}

#[tokio::test]
async fn casting_a_folder_expands_to_its_playable_children() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    // A series with two real episodes and one virtual (missing) one.
    let series = Uuid::new_v4();
    crate::test_support::seed_folder_item(
        &db,
        series,
        ferrofin_model::data::BaseItemKind::Series,
        "Show",
        None,
    )
    .await;
    let ep_a = Uuid::new_v4();
    let ep_b = Uuid::new_v4();
    let ep_missing = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        ep_a,
        ferrofin_model::data::BaseItemKind::Episode,
        "A Episode",
    )
    .await;
    crate::test_support::seed_named_item(
        &db,
        ep_b,
        ferrofin_model::data::BaseItemKind::Episode,
        "B Episode",
    )
    .await;
    crate::test_support::seed_episode(&db, ep_missing, "k", 1, 3, true, None).await;
    for child in [ep_a, ep_b, ep_missing] {
        seed_ancestor(&db, child, series).await;
    }

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![series]))
        .await
        .unwrap();

    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        vec![ep_a, ep_b],
        "the series expands to its real episodes in SortName order, minus the virtual one"
    );
}

#[tokio::test]
async fn casting_a_box_set_expands_to_its_linked_members() {
    use crate::linked_children_service::FerrofinLinkedChildrenService;
    use ferrofin_traits::persistence::LinkedChildrenService;

    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    // A box set's membership is a manual LinkedChildren edge, NOT the physical
    // `AncestorIds` closure the recursive folder query walks — so expanding it
    // the folder way yields nothing and the cast silently plays an empty queue.
    let boxset = Uuid::new_v4();
    crate::test_support::seed_folder_item(
        &db,
        boxset,
        ferrofin_model::data::BaseItemKind::BoxSet,
        "Trilogy",
        None,
    )
    .await;
    let links = FerrofinLinkedChildrenService::new(db.clone());
    let mut members = Vec::new();
    for name in ["A Part", "B Part"] {
        let id = Uuid::new_v4();
        crate::test_support::seed_named_item(
            &db,
            id,
            ferrofin_model::data::BaseItemKind::Movie,
            name,
        )
        .await;
        set_sort_name(&db, id, name).await;
        links
            .upsert_linked_child(boxset, id, 0)
            .await
            .expect("link");
        members.push(id);
    }

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![boxset]))
        .await
        .unwrap();

    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        members,
        "the box set expands to its linked members, in SortName order"
    );
}

#[tokio::test]
async fn casting_a_playlist_expands_through_a_nested_box_set() {
    use crate::linked_children_service::FerrofinLinkedChildrenService;
    use ferrofin_traits::persistence::LinkedChildrenService;

    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    let playlist = Uuid::new_v4();
    let boxset = Uuid::new_v4();
    for (id, kind, name) in [
        (
            playlist,
            ferrofin_model::data::BaseItemKind::Playlist,
            "Mix",
        ),
        (
            boxset,
            ferrofin_model::data::BaseItemKind::BoxSet,
            "Trilogy",
        ),
    ] {
        crate::test_support::seed_folder_item(&db, id, kind, name, None).await;
    }
    let movie = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        movie,
        ferrofin_model::data::BaseItemKind::Movie,
        "Part One",
    )
    .await;

    let links = FerrofinLinkedChildrenService::new(db.clone());
    links
        .upsert_linked_child(playlist, boxset, 0)
        .await
        .expect("link");
    links
        .upsert_linked_child(boxset, movie, 0)
        .await
        .expect("link");

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![playlist]))
        .await
        .unwrap();

    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        vec![movie],
        "nesting is flattened, not left as a container id the client cannot play"
    );
}

#[tokio::test]
async fn a_member_reachable_twice_is_queued_once() {
    use crate::linked_children_service::FerrofinLinkedChildrenService;
    use ferrofin_traits::persistence::LinkedChildrenService;

    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    // The movie is linked into the playlist directly AND through a nested box
    // set, so a blind flatten would queue it twice.
    let playlist = Uuid::new_v4();
    let boxset = Uuid::new_v4();
    for (id, kind, name) in [
        (
            playlist,
            ferrofin_model::data::BaseItemKind::Playlist,
            "Mix",
        ),
        (
            boxset,
            ferrofin_model::data::BaseItemKind::BoxSet,
            "Trilogy",
        ),
    ] {
        crate::test_support::seed_folder_item(&db, id, kind, name, None).await;
    }
    let movie = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        movie,
        ferrofin_model::data::BaseItemKind::Movie,
        "Part One",
    )
    .await;

    let links = FerrofinLinkedChildrenService::new(db.clone());
    links
        .upsert_linked_child(playlist, movie, 0)
        .await
        .expect("link");
    links
        .upsert_linked_child(playlist, boxset, 0)
        .await
        .expect("link");
    links
        .upsert_linked_child(boxset, movie, 0)
        .await
        .expect("link");

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![playlist]))
        .await
        .unwrap();

    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        vec![movie],
        "a member reachable by two paths appears once, as upstream's keyed accumulation gives"
    );
}

#[tokio::test]
async fn a_container_member_with_an_unparseable_id_is_skipped_not_nil() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    // Degrading the unparseable id to the nil GUID would be far worse than a
    // bad entry: `translate_query` skips the parent predicate entirely when
    // `parent_id` is nil, so the "container" would expand to the whole library.
    let boxset = Uuid::new_v4();
    crate::test_support::seed_folder_item(
        &db,
        boxset,
        ferrofin_model::data::BaseItemKind::BoxSet,
        "Trilogy",
        None,
    )
    .await;
    let good = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        good,
        ferrofin_model::data::BaseItemKind::Movie,
        "Part One",
    )
    .await;
    {
        use ferrofin_traits::persistence::LinkedChildrenService;
        crate::linked_children_service::FerrofinLinkedChildrenService::new(db.clone())
            .upsert_linked_child(boxset, good, 0)
            .await
            .expect("link");
    }
    crate::test_support::seed_child_with_raw_id(
        &db,
        "not-a-guid",
        ferrofin_model::data::BaseItemKind::Movie,
        boxset,
    )
    .await;
    // An unrelated item that must NOT appear: its presence would mean the
    // parent scope was dropped.
    let elsewhere = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        elsewhere,
        ferrofin_model::data::BaseItemKind::Movie,
        "Unrelated",
    )
    .await;

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![boxset]))
        .await
        .unwrap();

    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        vec![good],
        "the corrupt row is dropped and the scope holds — no nil GUID, no library-wide queue"
    );
}

#[tokio::test]
async fn casting_a_plain_item_passes_through_unexpanded() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    let movie = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        movie,
        ferrofin_model::data::BaseItemKind::Movie,
        "Movie",
    )
    .await;

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command(
        "",
        &session_id,
        &ferrofin_model::session::PlayRequest {
            play_command: ferrofin_model::session::PlayCommand::PlayNext,
            ..play_now(vec![movie])
        },
    )
    .await
    .unwrap();

    let data = only_pushed_data(&received);
    assert_eq!(pushed_item_ids(&data), vec![movie]);
    assert_eq!(
        data["PlayCommand"], "PlayNext",
        "a queue command is preserved, not rewritten"
    );
}

#[tokio::test]
async fn casting_a_music_genre_expands_to_the_tracks_tagged_with_it() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user_uuid = Uuid::new_v4();
    let user = seed_named_user(&db, user_uuid, "alice").await;
    // Before `allow_playback`, which upserts over the default set.
    crate::test_support::grant_default_permissions(&db, user_uuid).await;
    allow_playback(&db, &user).await;

    // A music genre is stored as a by-name folder row; tagged items reference it.
    let genre = Uuid::new_v4();
    crate::test_support::seed_folder_item(
        &db,
        genre,
        ferrofin_model::data::BaseItemKind::MusicGenre,
        "Jazz",
        None,
    )
    .await;
    let track = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        track,
        ferrofin_model::data::BaseItemKind::Audio,
        "Track",
    )
    .await;
    crate::test_support::seed_item_genre(&db, track, "Jazz").await;
    // The by-name filter joins the item's `ItemValues.CleanValue` to the genre
    // row's `CleanName`, which the scanner writes and the fixture must too.
    crate::test_support::set_clean_name(&db, genre, "jazz").await;
    // Expanding the genre queries with no scope but with a user, so the track
    // needs a library above it and the user needs to be able to see it.
    crate::test_support::seed_library_over(&db, &[track]).await;

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![genre]))
        .await
        .unwrap();

    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        vec![track],
        "the genre expands to the tagged track, not to itself"
    );
}

/// Sets an item's `ProductionYear` through the production repository save.
async fn set_production_year(db: &Database, id: Uuid, year: i32) {
    let mut row = library_manager(db)
        .get_item_by_id(id)
        .await
        .expect("load item")
        .expect("item present");
    row.production_year = Some(year.into());
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(std::slice::from_ref(&row))
        .await
        .expect("set production year");
}

/// Each by-name kind's `GetTaggedItems` type filter, then
/// `TranslateItemForPlayback`'s `.Where(i => i is not IItemByName)`
/// (v12.4 `SessionManager.cs:1466-1485`; `Genre.cs`, `MusicGenre.cs`,
/// `MusicArtist.cs` and `Year.cs` `GetTaggedItems`), for a target session with
/// a user and one without. Upstream's `PlayCommandQueueTests` case is the music genre's:
/// it tags a by-name artist (not a folder) beside the song. A stock Jellyfin
/// 12.4 queued the same for a scanned movie and song sharing a genre name.
#[tokio::test]
async fn casting_a_by_name_item_queues_only_the_playable_items_of_its_kind() {
    use ferrofin_db::enums::ItemValueType;
    use std::collections::BTreeSet;
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user_uuid = Uuid::new_v4();
    let user = seed_named_user(&db, user_uuid, "alice").await;
    crate::test_support::grant_default_permissions(&db, user_uuid).await;
    allow_playback(&db, &user).await;

    let by_name = |kind, name: &'static str| {
        let db = db.clone();
        async move {
            let id = Uuid::new_v4();
            crate::test_support::seed_named_item(&db, id, kind, name).await;
            crate::test_support::set_clean_name(&db, id, name).await;
            id
        }
    };
    let genre = by_name(BaseItemKind::Genre, "Comedy").await;
    let music_genre = by_name(BaseItemKind::MusicGenre, "Comedy").await;
    let year = by_name(BaseItemKind::Year, "2001").await;
    // `int.TryParse` fails, and `Year.GetTaggedItems` answers nothing.
    let not_a_year = by_name(BaseItemKind::Year, "MMI").await;
    let studio = by_name(BaseItemKind::Studio, "Studio").await;
    let person = by_name(BaseItemKind::Person, "Actor").await;
    let artist = Uuid::new_v4();
    crate::test_support::seed_music_artist_item(&db, artist, "Band").await;

    let movie = Uuid::new_v4();
    let track = Uuid::new_v4();
    let audiobook = Uuid::new_v4();
    crate::test_support::seed_named_item(&db, movie, BaseItemKind::Movie, "Movie").await;
    crate::test_support::seed_named_item(&db, track, BaseItemKind::Audio, "Track").await;
    crate::test_support::seed_named_item(&db, audiobook, BaseItemKind::AudioBook, "Book").await;
    for id in [movie, track, artist] {
        crate::test_support::seed_item_genre(&db, id, "Comedy").await;
    }
    for id in [track, audiobook] {
        crate::test_support::seed_item_value(&db, id, ItemValueType::Artist, "Band").await;
    }
    for id in [movie, artist] {
        crate::test_support::seed_item_value(&db, id, ItemValueType::Studios, "Studio").await;
    }
    // The year row itself has only its name, as `/Years/{year}` stores it.
    for id in [movie, track, person, artist] {
        set_production_year(&db, id, 2001).await;
    }
    crate::test_support::seed_library_over(&db, &[movie, track, audiobook]).await;

    let (with_user, with_user_pushes) = cast_target(&mgr, bus.as_ref(), &user, "dev-user").await;
    let without_user = mgr
        .log_session_activity("Web", "1.0", "dev-none", "TV", "e", None)
        .await
        .unwrap()
        .id
        .unwrap();
    let without_user_pushes = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&without_user_pushes);
    bus.register(
        without_user.clone(),
        Box::new(move |msg| sink.lock().unwrap().push(msg)),
    );

    for (cast, expected) in [
        (genre, vec![movie]),
        (music_genre, vec![track]),
        (artist, vec![track]),
        (studio, vec![movie]),
        (year, vec![movie, track]),
        (not_a_year, vec![]),
    ] {
        for (session_id, received) in [
            (&with_user, &with_user_pushes),
            (&without_user, &without_user_pushes),
        ] {
            mgr.send_play_command("", session_id, &play_now(vec![cast]))
                .await
                .unwrap();
            let queued: BTreeSet<Uuid> = pushed_item_ids(&only_pushed_data(received))
                .into_iter()
                .collect();
            received.lock().unwrap().clear();
            assert_eq!(
                queued,
                expected.iter().copied().collect(),
                "cast of {cast} to {session_id}"
            );
        }
    }
}

#[tokio::test]
async fn casting_a_nonexistent_id_contributes_nothing() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![Uuid::new_v4()]))
        .await
        .unwrap();

    // C# logs and drops the id rather than failing the whole command.
    let found = pushed_item_ids(&only_pushed_data(&received));
    assert!(found.is_empty(), "{found:?}");
}

/// Both translators start with `GetItemById(id)`, which throws
/// `ArgumentException` ("Guid can't be empty") for the nil id: a cast naming
/// it is refused, after `GetSessionToRemoteControl`'s 404, and nothing is sent.
#[tokio::test]
async fn casting_the_nil_id_is_refused_after_the_session_lookup() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;

    let missing = mgr
        .send_play_command("", "no-such-session", &play_now(vec![Uuid::nil()]))
        .await;
    assert!(
        matches!(missing, Err(ServiceError::NotFound(_))),
        "{missing:?}"
    );

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    for play_command in [
        ferrofin_model::session::PlayCommand::PlayNow,
        ferrofin_model::session::PlayCommand::PlayInstantMix,
    ] {
        let refused = mgr
            .send_play_command(
                "",
                &session_id,
                &ferrofin_model::session::PlayRequest {
                    play_command,
                    ..play_now(vec![Uuid::new_v4(), Uuid::nil()])
                },
            )
            .await;
        assert!(
            matches!(refused, Err(ServiceError::InvalidInput(_))),
            "{play_command:?}: {refused:?}"
        );
    }
    assert!(received.lock().unwrap().is_empty());
}

#[tokio::test]
async fn play_shuffle_becomes_play_now_over_the_expanded_list() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    let album = Uuid::new_v4();
    crate::test_support::seed_folder_item(
        &db,
        album,
        ferrofin_model::data::BaseItemKind::MusicAlbum,
        "Album",
        None,
    )
    .await;
    let mut tracks = Vec::new();
    for n in 0..8 {
        let id = Uuid::new_v4();
        crate::test_support::seed_named_item(
            &db,
            id,
            ferrofin_model::data::BaseItemKind::Audio,
            &format!("Track {n}"),
        )
        .await;
        seed_ancestor(&db, id, album).await;
        tracks.push(id);
    }

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command(
        "",
        &session_id,
        &ferrofin_model::session::PlayRequest {
            play_command: ferrofin_model::session::PlayCommand::PlayShuffle,
            ..play_now(vec![album])
        },
    )
    .await
    .unwrap();

    let data = only_pushed_data(&received);
    assert_eq!(
        data["PlayCommand"], "PlayNow",
        "the client never sees an unresolved PlayShuffle"
    );
    let mut ids = pushed_item_ids(&data);
    let mut expected = tracks.clone();
    ids.sort();
    expected.sort();
    assert_eq!(
        ids, expected,
        "shuffling permutes the queue, it does not drop from it"
    );
}

#[tokio::test]
async fn play_instant_mix_becomes_play_now_over_the_mix() {
    let db = test_db().await;
    let bus: Arc<dyn ferrofin_traits::session_bus::SessionMessageBus> =
        Arc::new(crate::FerrofinSessionMessageBus::new());
    let mix: Vec<Uuid> = Vec::from_fn(3, |_| Uuid::new_v4());
    let mgr = Arc::new(
        manager(&db)
            .as_ref()
            .clone()
            .with_session_bus(Arc::clone(&bus))
            .with_music_manager(Arc::new(CannedMix { items: mix.clone() })),
    );
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    let seed = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        seed,
        ferrofin_model::data::BaseItemKind::Audio,
        "Seed",
    )
    .await;

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command(
        "",
        &session_id,
        &ferrofin_model::session::PlayRequest {
            play_command: ferrofin_model::session::PlayCommand::PlayInstantMix,
            ..play_now(vec![seed])
        },
    )
    .await
    .unwrap();

    let data = only_pushed_data(&received);
    assert_eq!(data["PlayCommand"], "PlayNow");
    assert_eq!(pushed_item_ids(&data), mix);
}

#[tokio::test]
async fn instant_mix_without_a_music_manager_plays_the_seed_item() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;

    let seed = Uuid::new_v4();
    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command(
        "",
        &session_id,
        &ferrofin_model::session::PlayRequest {
            play_command: ferrofin_model::session::PlayCommand::PlayInstantMix,
            ..play_now(vec![seed])
        },
    )
    .await
    .unwrap();

    let data = only_pushed_data(&received);
    assert_eq!(data["PlayCommand"], "PlayNow");
    assert_eq!(
        pushed_item_ids(&data),
        vec![seed],
        "the cast degrades to the seed item rather than failing"
    );
}

#[tokio::test]
async fn casting_stamps_the_controlling_user_on_play_and_playstate() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let controller_id = Uuid::new_v4();
    let controller = seed_named_user(&db, controller_id, "controller").await;
    set_permission(
        &db,
        &controller.id,
        PermissionKind::EnableRemoteControlOfOtherUsers,
        true,
    )
    .await
    .unwrap();
    let target_user = seed_named_user(&db, Uuid::new_v4(), "target").await;
    allow_playback(&db, &target_user).await;

    let controlling_session = mgr
        .log_session_activity(
            "Web",
            "1.0",
            "dev-controller",
            "Phone",
            "e",
            Some(&controller),
        )
        .await
        .unwrap()
        .id
        .unwrap();
    let (target_session, received) =
        cast_target(&mgr, bus.as_ref(), &target_user, "dev-target").await;

    let movie = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        movie,
        ferrofin_model::data::BaseItemKind::Movie,
        "Movie",
    )
    .await;
    mgr.send_play_command(
        &controlling_session,
        &target_session,
        &play_now(vec![movie]),
    )
    .await
    .unwrap();
    assert_eq!(
        only_pushed_data(&received)["ControllingUserId"],
        serde_json::json!(controller_id.simple().to_string()),
        "the target learns who cast to it"
    );

    received.lock().unwrap().clear();
    mgr.send_playstate_command(
        &controlling_session,
        &target_session,
        &ferrofin_model::session::PlaystateRequest {
            command: ferrofin_model::session::PlaystateCommand::Pause,
            ..ferrofin_model::session::PlaystateRequest::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        only_pushed_data(&received)["ControllingUserId"],
        serde_json::json!(controller_id.simple().to_string()),
        "C# stamps the playstate command with the dashless guid form"
    );
}

#[tokio::test]
async fn casting_to_a_user_without_playback_permission_is_rejected() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    // `EnableMediaPlayback` is off for a bare seeded user.
    let user = seed_named_user(&db, Uuid::new_v4(), "noplay").await;
    let movie = Uuid::new_v4();
    crate::test_support::seed_named_item(
        &db,
        movie,
        ferrofin_model::data::BaseItemKind::Movie,
        "Movie",
    )
    .await;

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    let err = mgr
        .send_play_command("", &session_id, &play_now(vec![movie]))
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::InvalidInput(_)), "{err:?}");
    assert!(
        received.lock().unwrap().is_empty(),
        "a rejected cast pushes nothing"
    );
}

/// `Series.GetEpisodes` lists episodes season by season, so an episode no
/// season takes is not queued, and `episodes.Count > 0` leaves the cast alone.
/// An episode stored directly under the series takes the season with its
/// season number (`Episode.FindSeasonId`).
#[tokio::test]
async fn casting_one_episode_queues_the_rest_of_its_season() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let mut user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;
    // Through the real user writer, so the fixture exercises the same column
    // mapping production does.
    user.enable_next_episode_auto_play = true;
    FerrofinUserManager::new(db.clone())
        .update_user(&user)
        .await
        .expect("update user");

    let key = "show-key";
    let series = Uuid::new_v4();
    crate::test_support::seed_folder_item(&db, series, BaseItemKind::Series, "Show", None).await;
    place_tv_row(&db, series, |row| {
        row.presentation_unique_key = Some(key.to_owned());
    })
    .await;
    let mut episodes = Vec::new();
    for n in 1..=3 {
        let id = Uuid::new_v4();
        crate::test_support::seed_named_item(&db, id, BaseItemKind::Episode, &format!("Ep {n}"))
            .await;
        place_tv_row(&db, id, |row| {
            row.parent_id = Some(guid_to_db(series));
            row.series_id = Some(guid_to_db(series));
            row.series_presentation_unique_key = Some(key.to_owned());
            row.parent_index_number = Some(1);
            row.index_number = Some(n);
            row.sort_name = Some(format!("001 - {n:04} - Ep {n}"));
        })
        .await;
        seed_ancestor(&db, id, series).await;
        episodes.push(id);
    }

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![episodes[1]]))
        .await
        .unwrap();
    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        vec![episodes[1]],
        "no season lists the episodes, so the cast plays alone"
    );
    received.lock().unwrap().clear();

    let season = Uuid::new_v4();
    crate::test_support::seed_folder_item(
        &db,
        season,
        BaseItemKind::Season,
        "Season 1",
        Some(series),
    )
    .await;
    place_tv_row(&db, season, |row| {
        row.index_number = Some(1);
        row.series_id = Some(guid_to_db(series));
        row.series_presentation_unique_key = Some(key.to_owned());
        row.sort_name = Some("0001".to_owned());
    })
    .await;
    mgr.send_play_command("", &session_id, &play_now(vec![episodes[1]]))
        .await
        .unwrap();
    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        vec![episodes[1], episodes[2]],
        "auto-play queues from the cast episode to the end of its season"
    );
    received.lock().unwrap().clear();

    // Without a SeriesId, `Episode.Series` is `FindParent<Series>()`: up the
    // ParentId chain, through the season to the series.
    for &id in &episodes {
        place_tv_row(&db, id, |row| {
            row.series_id = None;
            row.parent_id = Some(guid_to_db(season));
            row.season_id = Some(guid_to_db(season));
        })
        .await;
    }
    mgr.send_play_command("", &session_id, &play_now(vec![episodes[1]]))
        .await
        .unwrap();
    assert_eq!(
        pushed_item_ids(&only_pushed_data(&received)),
        vec![episodes[1], episodes[2]],
        "the series is found up the parent chain"
    );
}

/// Saves a TV row's relations, numbers and sort key through the production
/// repository save, which keeps them as given.
async fn place_tv_row(db: &Database, id: Uuid, edit: impl FnOnce(&mut BaseItemEntity)) {
    let mut row = library_manager(db)
        .get_item_by_id(id)
        .await
        .expect("load row")
        .expect("row present");
    edit(&mut row);
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(std::slice::from_ref(&row))
        .await
        .expect("place row");
}

/// `SendPlayCommand` continues a lone episode with `Series.GetEpisodes`: the
/// seasons under the series' presentation key, a second series row sharing it
/// included, in `SortName` order, each in aired order, with a special that
/// aired inside a season (`DisplaySpecialsWithinSeasons`, on by default)
/// listed there and not in season 0.
#[tokio::test]
async fn casting_one_episode_continues_through_the_seasons_in_aired_order() {
    let db = test_db().await;
    let (mgr, bus) = cast_manager(&db);
    let mut user = seed_named_user(&db, Uuid::new_v4(), "alice").await;
    allow_playback(&db, &user).await;
    user.enable_next_episode_auto_play = true;
    FerrofinUserManager::new(db.clone())
        .update_user(&user)
        .await
        .expect("update user");

    let key = "show-key";
    let [series, other_series] = [Uuid::new_v4(), Uuid::new_v4()];
    for id in [series, other_series] {
        crate::test_support::seed_folder_item(&db, id, BaseItemKind::Series, "Show", None).await;
        place_tv_row(&db, id, |row| {
            row.presentation_unique_key = Some(key.to_owned());
        })
        .await;
    }
    // (season id, its series, its number)
    let seasons = [
        (Uuid::new_v4(), series, 0),
        (Uuid::new_v4(), series, 1),
        (Uuid::new_v4(), other_series, 2),
    ];
    for (id, parent, number) in seasons {
        crate::test_support::seed_folder_item(
            &db,
            id,
            BaseItemKind::Season,
            &format!("Season {number}"),
            Some(parent),
        )
        .await;
        place_tv_row(&db, id, |row| {
            row.index_number = Some(number);
            row.series_id = Some(guid_to_db(parent));
            row.series_presentation_unique_key = Some(key.to_owned());
            row.sort_name = Some(format!("{number:04}"));
            row.presentation_unique_key = Some(format!("{key}-{number}"));
        })
        .await;
        seed_ancestor(&db, id, parent).await;
    }
    // (name, season index, season number, episode number, aired position)
    let episodes = [
        ("E1", 1, 1, 1, None),
        ("E2", 1, 1, 2, None),
        ("E3", 1, 1, 3, None),
        (
            "Special",
            0,
            0,
            1,
            Some(r#"{"AirsBeforeSeasonNumber":1,"AirsBeforeEpisodeNumber":3}"#),
        ),
        ("E4", 2, 2, 1, None),
    ];
    let mut ids = std::collections::HashMap::new();
    for (name, season, season_number, number, aired) in episodes {
        let id = Uuid::new_v4();
        let (season_id, series_id, _) = seasons[season];
        crate::test_support::seed_named_item(&db, id, BaseItemKind::Episode, name).await;
        place_tv_row(&db, id, |row| {
            row.parent_id = Some(guid_to_db(season_id));
            row.season_id = Some(guid_to_db(season_id));
            row.series_id = Some(guid_to_db(series_id));
            row.series_presentation_unique_key = Some(key.to_owned());
            row.parent_index_number = Some(season_number);
            row.index_number = Some(number);
            row.sort_name = Some(format!("{season_number:03} - {number:04} - {name}"));
            row.data = aired.map(str::to_owned);
        })
        .await;
        seed_ancestor(&db, id, series_id).await;
        ids.insert(name, id);
    }

    let (session_id, received) = cast_target(&mgr, bus.as_ref(), &user, "dev-cast").await;
    mgr.send_play_command("", &session_id, &play_now(vec![ids["E1"]]))
        .await
        .unwrap();

    let expected: Vec<Uuid> = ["E1", "E2", "Special", "E3", "E4"]
        .iter()
        .map(|name| ids[name])
        .collect();
    assert_eq!(pushed_item_ids(&only_pushed_data(&received)), expected);
}

/// `MaxActiveSessions` is a check-then-act: the count is read from the live
/// session pool, but the session it is counting for is only inserted several
/// awaits later (device row, `upsert_session`). Without the admission gate every
/// login in a concurrent burst reads the same pre-burst count and all of them
/// are admitted — a user capped at one session gets as many as the burst is
/// wide (measured over real HTTP: 23 of 24 accepted, where the sequential
/// control accepts exactly 1).
///
/// Each login uses a DISTINCT device id, so every admitted login is its own
/// session; a shared device id would collapse them into one and hide the bug.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_logins_cannot_exceed_max_active_sessions() {
    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "capped").await;
    // Cap the account through the same API an admin uses, then allow the
    // devices (`update_policy` does not touch `EnableAllDevices`).
    let users: Arc<dyn ferrofin_traits::library::UserManager> =
        Arc::new(crate::user_manager::FerrofinUserManager::new(db.clone()));
    users
        .update_policy(
            user_id,
            &ferrofin_model::users::UserPolicy {
                max_active_sessions: 1,
                ..ferrofin_model::users::UserPolicy::default()
            },
        )
        .await
        .unwrap();
    set_permission(&db, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();

    let logins = 16;
    let gate = Arc::new(tokio::sync::Barrier::new(logins));
    let mut tasks = Vec::new();
    for i in 0..logins {
        let mgr = Arc::clone(&mgr);
        let gate = Arc::clone(&gate);
        tasks.push(tokio::spawn(async move {
            let request = AuthenticationRequest {
                user_id: Some(user_id),
                app: Some("Web".to_owned()),
                app_version: Some("1.0".to_owned()),
                device_id: Some(format!("dev-{i}")),
                device_name: Some("Chrome".to_owned()),
                ..AuthenticationRequest::default()
            };
            gate.wait().await;
            mgr.authenticate_direct(&request).await
        }));
    }

    let mut admitted = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => admitted += 1,
            Err(ServiceError::Forbidden(msg)) => {
                assert!(msg.contains("maximum number of sessions"), "{msg}");
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    assert_eq!(
        admitted, 1,
        "MaxActiveSessions = 1 must admit exactly one login, not {admitted}"
    );
    let live = mgr
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .unwrap()
        .len();
    assert_eq!(live, 1, "and exactly one session may be live afterwards");
}

#[rstest::rstest]
#[case(-1, 3)]
#[case(0, 3)]
#[case(1, 1)]
#[case(2, 2)]
#[tokio::test]
async fn saved_session_limits_apply_to_new_logins(#[case] cap: i32, #[case] admitted: usize) {
    use ferrofin_traits::library::UserManager;
    let db = test_db().await;
    let mgr = manager(&db);
    let users = crate::user_manager::FerrofinUserManager::new(db.clone());
    let user = users.create_user("session-cap").await.unwrap();
    let uid = Uuid::parse_str(&user.id).unwrap();
    let mut policy = ferrofin_model::users::UserPolicy {
        max_active_sessions: cap,
        enable_all_devices: true,
        ..Default::default()
    };
    users.update_policy(uid, &policy).await.unwrap();
    let mut request = AuthenticationRequest {
        user_id: Some(uid),
        app: Some("Web".into()),
        app_version: Some("1.0".into()),
        device_name: Some("Browser".into()),
        ..Default::default()
    };
    for i in 0..3 {
        request.device_id = Some(format!("cap-device-{i}"));
        let result = mgr.authenticate_direct(&request).await;
        if i < admitted {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(matches!(result, Err(ServiceError::Forbidden(_))));
        }
    }
    if cap > 0 {
        request.device_id = Some("cap-device-0".into());
        assert!(
            matches!(
                mgr.authenticate_direct(&request).await,
                Err(ServiceError::Forbidden(_))
            ),
            "same-device login still checks the cap before replacing its session"
        );
    }
    policy.max_active_sessions = 1;
    users.update_policy(uid, &policy).await.unwrap();
    assert_eq!(
        mgr.get_sessions(Uuid::nil(), None, None, None, true)
            .await
            .unwrap()
            .len(),
        admitted,
        "lowering does not evict existing sessions"
    );
    request.device_id = Some("one-more".into());
    assert!(matches!(
        mgr.authenticate_direct(&request).await,
        Err(ServiceError::Forbidden(_))
    ));
}

#[tokio::test]
async fn remote_control_permission_gates_delivery_and_saved_changes() {
    let db = test_db().await;
    // As the server runs: the permission is read from the policy cache.
    db.enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
    let (mgr, bus) = cast_manager(&db);
    let alice = seed_named_user(&db, Uuid::new_v4(), "controller").await;
    let alice_id = Uuid::parse_str(&alice.id).unwrap();
    let bob = seed_named_user(&db, Uuid::new_v4(), "target").await;
    let controller = mgr
        .log_session_activity("Web", "1", "control", "Control", "e", Some(&alice))
        .await
        .unwrap()
        .id
        .unwrap();
    let (target, received) = cast_target(&mgr, bus.as_ref(), &bob, "target").await;
    let command = ferrofin_model::session::PlaystateRequest {
        command: ferrofin_model::session::PlaystateCommand::Pause,
        ..Default::default()
    };
    for enabled in [false, true, false] {
        set_permission(
            &db,
            &alice.id,
            PermissionKind::EnableRemoteControlOfOtherUsers,
            enabled,
        )
        .await
        .unwrap();
        received.lock().unwrap().clear();
        let result = mgr
            .send_playstate_command(&controller, &target, &command)
            .await;
        assert_eq!(result.is_ok(), enabled);
        assert_eq!(received.lock().unwrap().len(), usize::from(enabled));
    }
    set_permission(&db, &alice.id, PermissionKind::IsAdministrator, true)
        .await
        .unwrap();
    assert!(
        matches!(
            mgr.assert_can_control(&controller, &target).await,
            Err(ServiceError::Forbidden(_))
        ),
        "admin is not an override here"
    );
    mgr.assert_can_control(&controller, &controller)
        .await
        .unwrap();
    mgr.add_additional_user(&target, alice_id).await.unwrap();
    mgr.assert_can_control(&controller, &target).await.unwrap();
    mgr.remove_additional_user(&target, alice_id).await.unwrap();
    mgr.assert_can_control("", &target).await.unwrap();
    let public = mgr
        .log_session_activity("Public", "1", "shared", "Shared", "e", None)
        .await
        .unwrap()
        .id
        .unwrap();
    mgr.assert_can_control(&controller, &public).await.unwrap();
    mgr.assert_can_control(&public, &target).await.unwrap();
    assert!(matches!(
        mgr.assert_can_control("missing", &target).await,
        Err(ServiceError::NotFound(_))
    ));
}

#[tokio::test]
async fn shared_device_filter_uses_the_requested_user_and_device_access() {
    let db = test_db().await;
    // As the server runs: every permission below is read from the policy
    // cache, so each change must reach the next listing through its invalidation.
    db.enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
    let (mgr, bus) = cast_manager(&db);
    let alice = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let id = Uuid::parse_str(&alice.id).unwrap();
    set_permission(&db, &alice.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();
    let (own, _) = cast_target(&mgr, bus.as_ref(), &alice, "own").await;
    mgr.report_capabilities(
        &own,
        &ClientCapabilities {
            supports_media_control: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let public = mgr
        .log_session_activity("Public", "1", "shared", "Shared", "e", None)
        .await
        .unwrap()
        .id
        .unwrap();
    mgr.report_capabilities(
        &public,
        &ClientCapabilities {
            supports_media_control: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    bus.register(public.clone(), Box::new(|_| {}));
    for enabled in [false, true, false] {
        set_permission(
            &db,
            &alice.id,
            PermissionKind::EnableSharedDeviceControl,
            enabled,
        )
        .await
        .unwrap();
        let listed = mgr
            .get_sessions(id, None, None, Some(id), false)
            .await
            .unwrap();
        assert!(listed.iter().any(|s| s.id.as_deref() == Some(&own)));
        assert_eq!(
            listed.iter().any(|s| s.id.as_deref() == Some(&public)),
            enabled
        );
        let api_key = mgr
            .get_sessions(Uuid::nil(), None, None, Some(id), true)
            .await
            .unwrap();
        assert_eq!(
            api_key.iter().any(|s| s.id.as_deref() == Some(&public)),
            enabled,
            "API key filters by the named user's sharing preference"
        );
    }
    let sessions = mgr
        .get_sessions(id, None, None, Some(Uuid::new_v4()), false)
        .await
        .unwrap();
    assert!(sessions.is_empty(), "{sessions:?}");
    set_permission(&db, &alice.id, PermissionKind::EnableAllDevices, false)
        .await
        .unwrap();
    let sessions = mgr
        .get_sessions(id, None, None, Some(id), false)
        .await
        .unwrap();
    assert!(sessions.is_empty(), "{sessions:?}");
    let sessions = mgr
        .get_sessions(Uuid::nil(), None, None, Some(id), true)
        .await
        .unwrap();
    assert!(!sessions.is_empty(), "{sessions:?}");
}

/// `SessionManager.GetProgressItem` (`SessionManager.cs:742-756`): playing a
/// version of the item the client shows reports the shown item as `ItemId`
/// and the version as `MediaSourceId`, and the progress is kept against the
/// version; a media source id that is no version of the item keeps the item.
#[tokio::test]
async fn progress_is_kept_against_the_version_the_media_source_names() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::PlaybackProgressInfo;
    use ferrofin_traits::library::UserDataManager as _;

    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "viewer").await;
    let (primary, version, stranger) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for id in [primary, version, stranger] {
        crate::test_support::seed_item(&db, id, BaseItemKind::Movie).await;
        let mut row = crate::test_support::fetch_item(&db, id).await;
        row.run_time_ticks = Some(72_000_000_000);
        if id == version {
            row.owner_id = Some(guid_to_db(primary));
            row.primary_version_id = Some(guid_to_db(primary));
        }
        crate::test_support::save_item(&db, &row).await;
    }
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-v", "TV", "e", Some(&user))
        .await
        .unwrap();
    let report = |source: Uuid, ticks: i64| PlaybackProgressInfo {
        session_id: session.id.clone(),
        item_id: primary,
        media_source_id: Some(source.simple().to_string()),
        position_ticks: Some(ticks),
        ..PlaybackProgressInfo::default()
    };
    let user_data = FerrofinUserDataManager::new(
        db.clone(),
        Arc::new(FixedConfig {
            config: default_server_configuration(),
        }),
    );
    let position = |id: Uuid| {
        let user_data = &user_data;
        async move {
            user_data
                .get_user_data_dto(id, user_id)
                .await
                .unwrap()
                .map_or(0, |d| d.playback_position_ticks)
        }
    };

    let halfway = 36_000_000_000;
    mgr.on_playback_progress(&report(version, halfway), false)
        .await
        .unwrap();
    assert_eq!(position(version).await, halfway, "the version played");
    assert_eq!(position(primary).await, 0, "not the item shown");

    mgr.on_playback_progress(&report(stranger, halfway), false)
        .await
        .unwrap();
    assert_eq!(
        position(primary).await,
        halfway,
        "no version of it: the item"
    );
    assert_eq!(position(stranger).await, 0);
}

/// A session recreated mid-playback (a restart, a WebSocket-close session end,
/// a relogin) only ever receives progress reports: the client never resends
/// PlaybackStart. C# `OnPlaybackProgress` → `UpdateNowPlayingItem` restores the
/// now-playing item from the first one, and keeps the first pause's date.
#[tokio::test]
async fn progress_alone_restores_the_now_playing_item() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::PlaybackProgressInfo;

    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "viewer").await;
    let item_id = Uuid::new_v4();
    crate::test_support::seed_item(&db, item_id, BaseItemKind::Movie).await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-recreated", "TV", "e", Some(&user))
        .await
        .unwrap();
    assert!(!mgr.has_active_playback().await.unwrap());

    let paused = PlaybackProgressInfo {
        session_id: session.id.clone(),
        item_id,
        position_ticks: Some(1000),
        is_paused: true,
        can_seek: true,
        ..PlaybackProgressInfo::default()
    };
    mgr.on_playback_progress(&paused, false).await.unwrap();
    assert!(
        mgr.has_active_playback().await.unwrap(),
        "progress names the now-playing item"
    );
    let id = session.id.as_deref().unwrap();
    let first = mgr.get_session_snapshot(id).await.unwrap();
    assert_eq!(first.now_playing_item_id, Some(item_id));
    assert!(
        super::session_info_to_dto(&first)
            .play_state
            .unwrap()
            .can_seek,
        "the report's CanSeek (C# `PlayState.CanSeek = info.CanSeek`)"
    );
    let paused_since = first
        .last_paused_date
        .expect("a paused report dates the pause");

    // A later paused report keeps the date the pause began.
    mgr.on_playback_progress(&paused, false).await.unwrap();
    let again = mgr.get_session_snapshot(id).await.unwrap();
    assert_eq!(again.last_paused_date, Some(paused_since));
}

/// The rest of C# `UpdateNowPlayingItem`: an item the library cannot resolve
/// and a report without an item leave nothing playing, and an automated report
/// does not count as a check-in.
#[tokio::test]
async fn progress_names_only_items_the_library_knows() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::PlaybackProgressInfo;

    let db = test_db().await;
    let mgr = manager(&db);
    let user = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let item_id = Uuid::new_v4();
    crate::test_support::seed_item(&db, item_id, BaseItemKind::Movie).await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-unknown", "TV", "e", Some(&user))
        .await
        .unwrap();
    let id = session.id.as_deref().unwrap();
    let report = |item_id| PlaybackProgressInfo {
        session_id: session.id.clone(),
        item_id,
        ..PlaybackProgressInfo::default()
    };

    // The user-data write then rejects the unknown item; only the session
    // state matters here.
    let _ = mgr
        .on_playback_progress(&report(Uuid::new_v4()), false)
        .await;
    assert!(!mgr.has_active_playback().await.unwrap(), "unknown item");

    mgr.on_playback_progress(&report(item_id), false)
        .await
        .unwrap();
    assert!(mgr.has_active_playback().await.unwrap());
    let checked_in = mgr
        .get_session_snapshot(id)
        .await
        .unwrap()
        .last_playback_check_in;

    mgr.on_playback_progress(&report(item_id), true)
        .await
        .unwrap();
    assert_eq!(
        mgr.get_session_snapshot(id)
            .await
            .unwrap()
            .last_playback_check_in,
        checked_in,
        "an automated report is no check-in"
    );

    mgr.on_playback_progress(&report(Uuid::nil()), false)
        .await
        .unwrap();
    assert!(
        !mgr.has_active_playback().await.unwrap(),
        "no item reported"
    );
}

/// `LogSessionActivity` (`SessionManager.cs:244-292`) stamps the signed-in
/// user's `LastActivityDate` when the user's own date is more than a minute
/// old (never set counts as old), and not again within the minute, even
/// though the caller still holds the entity it read before the stamp, as a
/// request served from the auth cache does. A user active within the minute
/// is left as is.
#[tokio::test]
async fn session_activity_stamps_the_users_last_activity_at_most_once_a_minute() {
    let db = test_db().await;
    let mgr = manager(&db);
    let users = crate::user_manager::FerrofinUserManager::new(db.clone());
    let stored = |id: Uuid| {
        let users = &users;
        async move {
            users
                .get_user_by_id(id)
                .await
                .unwrap()
                .unwrap()
                .last_activity_date
        }
    };

    let alice_id = Uuid::new_v4();
    let alice = seed_named_user(&db, alice_id, "alice").await;
    assert_eq!(alice.last_activity_date, None);
    let before = chrono::Utc::now();
    mgr.log_session_activity("Web", "1.0", "dev-1", "Chrome", "1.2.3.4", Some(&alice))
        .await
        .unwrap();
    let stamped = stored(alice_id).await.expect("stamped");
    assert!(
        stamped >= before - chrono::Duration::seconds(1),
        "{stamped}"
    );

    let row_version = || async {
        users
            .get_user_by_id(alice_id)
            .await
            .unwrap()
            .unwrap()
            .row_version
    };
    let written = row_version().await;
    mgr.log_session_activity("Web", "1.0", "dev-1", "Chrome", "1.2.3.4", Some(&alice))
        .await
        .unwrap();
    assert_eq!(
        stored(alice_id).await,
        Some(stamped),
        "not again within the minute"
    );
    assert_eq!(row_version().await, written, "no write at all");

    let bob_id = Uuid::new_v4();
    let mut bob = seed_named_user(&db, bob_id, "bob").await;
    bob.last_activity_date = Some(chrono::Utc::now() - chrono::Duration::seconds(10));
    mgr.log_session_activity("Web", "1.0", "dev-2", "Chrome", "1.2.3.4", Some(&bob))
        .await
        .unwrap();
    assert_eq!(stored(bob_id).await, None, "active within the minute");
}

// ---- idle and inactive playback (C# `CheckForIdlePlayback` / `CheckForInactiveSteams`).

/// A session manager over `db` with its event manager exposed, for recording
/// what it publishes.
fn manager_with_events(db: &Database) -> (Arc<FerrofinSessionManager>, Arc<FerrofinEventManager>) {
    let config: Arc<dyn ServerConfigurationManager> = Arc::new(FixedConfig {
        config: default_server_configuration(),
    });
    let events = Arc::new(FerrofinEventManager::new());
    let mgr = Arc::new(FerrofinSessionManager::new(
        Arc::new(FerrofinUserManager::new(db.clone())),
        Arc::new(FerrofinDeviceManager::new(db.clone())),
        Arc::new(FerrofinUserDataManager::new(db.clone(), config)),
        library_manager(db),
        Arc::new(UnusedDtoService),
        Arc::clone(&events) as Arc<dyn ferrofin_traits::events::EventManager>,
        db.clone(),
        "server-1".to_owned(),
    ));
    (mgr, events)
}

/// Records the payloads published as `event`.
fn record_event(events: &FerrofinEventManager, event: &str) -> Arc<Mutex<Vec<serde_json::Value>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    events.subscribe(
        event,
        Arc::new(move |payload: &str| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(payload).expect("event payload"));
            crate::event_manager::consumer_done()
        }),
    );
    seen
}

/// A user's session playing a seeded movie from `position_ticks`, `paused` or
/// not. Returns the session id and the item id.
async fn playing_session(
    db: &Database,
    mgr: &FerrofinSessionManager,
    device: &str,
    position_ticks: Option<i64>,
    paused: bool,
) -> (String, Uuid, Uuid) {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::PlaybackStartInfo;

    let user_id = Uuid::new_v4();
    let user = seed_named_user(db, user_id, &format!("user-{device}")).await;
    let item_id = Uuid::new_v4();
    crate::test_support::seed_item(db, item_id, BaseItemKind::Movie).await;
    let session = mgr
        .log_session_activity("Web", "1.0", device, "TV", "e", Some(&user))
        .await
        .unwrap();
    let session_id = session.id.unwrap();
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: Some(session_id.clone()),
        item_id,
        media_source_id: Some(item_id.simple().to_string()),
        position_ticks,
        is_paused: paused,
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();
    (session_id, item_id, user_id)
}

/// `at` rounded up to the next millisecond: the rows hold millisecond
/// instants, so an exact boundary from `Utc::now()` must not fall below it.
fn millisecond_ceiling(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(at.timestamp_millis() + 1).unwrap_or(at)
}

/// Moves a session's last playback check-in back to `at`, directly in the
/// stored row on PostgreSQL (bypassing the database-clock write normalization).
async fn checked_in_at(mgr: &FerrofinSessionManager, session_id: &str, at: DateTime<Utc>) {
    let at = millisecond_ceiling(at);
    if mgr.durable_sessions() {
        let mut transaction = mgr.db.begin_row_write().await.expect("begin");
        let mut record = cluster_sessions::by_id_any(&mut transaction, session_id)
            .await
            .expect("read")
            .expect("session row");
        let version = record.row_version;
        record.last_playback_check_in_at_ms = at.timestamp_millis();
        cluster_sessions::update(&mut transaction, &record, version)
            .await
            .expect("update")
            .expect("row version");
        transaction.commit().await.expect("commit");
    } else {
        let mut sessions = mgr.sessions.lock().await;
        let session = sessions
            .values_mut()
            .find(|s| s.id == session_id)
            .expect("session");
        session.last_playback_check_in = at;
    }
}

/// Moves a session's `LastActivityDate` back to `at`.
async fn active_at(mgr: &FerrofinSessionManager, session_id: &str, at: DateTime<Utc>) {
    let at = millisecond_ceiling(at);
    if mgr.durable_sessions() {
        let mut transaction = mgr.db.begin_row_write().await.expect("begin");
        let mut record = cluster_sessions::by_id_any(&mut transaction, session_id)
            .await
            .expect("read")
            .expect("session row");
        let version = record.row_version;
        record.last_activity_at_ms = at.timestamp_millis();
        cluster_sessions::update(&mut transaction, &record, version)
            .await
            .expect("update")
            .expect("row version");
        transaction.commit().await.expect("commit");
    } else {
        let mut sessions = mgr.sessions.lock().await;
        let session = sessions
            .values_mut()
            .find(|s| s.id == session_id)
            .expect("session");
        session.last_activity_date = at;
    }
}

/// Moves every session's `LastActivityDate` to `at`.
async fn backdate_all_activity(mgr: &FerrofinSessionManager, at: DateTime<Utc>) {
    let at = millisecond_ceiling(at);
    if mgr.durable_sessions() {
        let mut transaction = mgr.db.begin_row_write().await.expect("begin");
        let records = cluster_sessions::live(&mut transaction)
            .await
            .expect("live sessions");
        for mut record in records {
            let version = record.row_version;
            record.last_activity_at_ms = at.timestamp_millis();
            cluster_sessions::update(&mut transaction, &record, version)
                .await
                .expect("update")
                .expect("row version");
        }
        transaction.commit().await.expect("commit");
    } else {
        let mut sessions = mgr.sessions.lock().await;
        for session in sessions.values_mut() {
            session.last_activity_date = at;
        }
    }
}

/// When the session last did something (`LastActivityDate`).
async fn activity_of(mgr: &FerrofinSessionManager, session_id: &str) -> DateTime<Utc> {
    mgr.with_sessions(|sessions| {
        sessions
            .values()
            .find(|s| s.id == session_id)
            .expect("session")
            .last_activity_date
    })
    .await
    .expect("read activity")
}

/// Moves the start of a session's pause back to `at`.
async fn paused_since(mgr: &FerrofinSessionManager, session_id: &str, at: DateTime<Utc>) {
    let at = millisecond_ceiling(at);
    if mgr.durable_sessions() {
        let mut transaction = mgr.db.begin_row_write().await.expect("begin");
        let mut record = cluster_sessions::by_id_any(&mut transaction, session_id)
            .await
            .expect("read")
            .expect("session row");
        let version = record.row_version;
        record.last_paused_at_ms = Some(at.timestamp_millis());
        cluster_sessions::update(&mut transaction, &record, version)
            .await
            .expect("update")
            .expect("row version");
        transaction.commit().await.expect("commit");
    } else {
        let mut sessions = mgr.sessions.lock().await;
        let session = sessions
            .values_mut()
            .find(|s| s.id == session_id)
            .expect("session");
        session.last_paused_date = Some(at);
    }
}

/// `IdlePlaybackTests.CheckForIdlePlayback_StopsAtLastClientReportedPosition`:
/// a session that has not checked in for more than five minutes is stopped at
/// the position the client last reported, `null` when it reported none.
#[rstest::rstest]
#[case(None, None)]
#[case(Some(123_456_789), Some(123_456_789))]
#[tokio::test]
async fn idle_playback_stops_at_the_last_client_reported_position(
    #[case] client_position_ticks: Option<i64>,
    #[case] expected_position_ticks: Option<i64>,
) {
    let db = test_db().await;
    let (mgr, events) = manager_with_events(&db);
    let stopped = record_event(&events, "PlaybackStopped");
    let (session_id, item_id, _) =
        playing_session(&db, &mgr, "dev-idle", client_position_ticks, false).await;
    let now = Utc::now();
    checked_in_at(&mgr, &session_id, now - chrono::Duration::seconds(301)).await;
    let active_before = activity_of(&mgr, &session_id).await;

    mgr.check_for_idle_playback(now).await;

    // Only the client's own requests mark the session active, as upstream:
    // the server stopping it does not.
    assert_eq!(activity_of(&mgr, &session_id).await, active_before);

    let stopped = stopped.lock().unwrap().clone();
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0]["SessionId"], session_id.as_str());
    assert_eq!(stopped[0]["ItemId"], serde_json::json!(item_id));
    assert_eq!(
        stopped[0]["PositionTicks"],
        serde_json::json!(expected_position_ticks)
    );
    assert!(!mgr.has_active_playback().await.unwrap());
}

/// `TotalMinutes > 5`: a session that checked in five minutes ago, or that is
/// not playing, is left alone.
#[tokio::test]
async fn a_recent_check_in_or_no_playback_is_not_idle() {
    let db = test_db().await;
    let (mgr, events) = manager_with_events(&db);
    let stopped = record_event(&events, "PlaybackStopped");
    let (session_id, _, _) = playing_session(&db, &mgr, "dev-recent", Some(10), false).await;
    let user = seed_named_user(&db, Uuid::new_v4(), "browsing").await;
    let browsing = mgr
        .log_session_activity("Web", "1.0", "dev-browse", "TV", "e", Some(&user))
        .await
        .unwrap()
        .id
        .unwrap();
    let now = Utc::now();
    checked_in_at(&mgr, &session_id, now - chrono::Duration::minutes(5)).await;
    checked_in_at(&mgr, &browsing, now - chrono::Duration::hours(1)).await;

    mgr.check_for_idle_playback(now).await;

    assert!(stopped.lock().unwrap().is_empty());
    assert!(mgr.has_active_playback().await.unwrap());
}

/// The idle stop reports the media source the client last named, so the
/// position is kept against the version that was playing, as a client's own
/// stop would (`GetProgressItem`), and the session forgets the source.
#[tokio::test]
async fn an_idle_stop_keeps_the_position_against_the_version_played() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::session::PlaybackStartInfo;
    use ferrofin_traits::library::UserDataManager as _;

    let db = test_db().await;
    let mgr = manager(&db);
    let user_id = Uuid::new_v4();
    let user = seed_named_user(&db, user_id, "viewer").await;
    let (primary, version) = (Uuid::new_v4(), Uuid::new_v4());
    for id in [primary, version] {
        crate::test_support::seed_item(&db, id, BaseItemKind::Movie).await;
        let mut row = crate::test_support::fetch_item(&db, id).await;
        row.run_time_ticks = Some(72_000_000_000);
        if id == version {
            row.owner_id = Some(guid_to_db(primary));
            row.primary_version_id = Some(guid_to_db(primary));
        }
        crate::test_support::save_item(&db, &row).await;
    }
    let session_id = mgr
        .log_session_activity("Web", "1.0", "dev-version", "TV", "e", Some(&user))
        .await
        .unwrap()
        .id
        .unwrap();
    let halfway = 36_000_000_000;
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: Some(session_id.clone()),
        item_id: primary,
        media_source_id: Some(version.simple().to_string()),
        position_ticks: Some(halfway),
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();
    let now = Utc::now();
    checked_in_at(&mgr, &session_id, now - chrono::Duration::minutes(6)).await;

    mgr.check_for_idle_playback(now).await;

    let user_data = FerrofinUserDataManager::new(
        db.clone(),
        Arc::new(FixedConfig {
            config: default_server_configuration(),
        }),
    );
    let position = |id: Uuid| {
        let user_data = &user_data;
        async move {
            user_data
                .get_user_data_dto(id, user_id)
                .await
                .unwrap()
                .map_or(0, |d| d.playback_position_ticks)
        }
    };
    assert_eq!(position(version).await, halfway, "the version played");
    assert_eq!(position(primary).await, 0, "not the item shown");
    let sessions = mgr.sessions.lock().await;
    let session = sessions
        .values()
        .find(|s| s.id == session_id)
        .expect("session");
    assert!(session.now_playing_item_id.is_none());
    assert!(session.play_state.media_source_id.is_none());
}

/// One tick of the loop: the inactive check only with a threshold above 0,
/// the idle check only on every fifth minute.
#[tokio::test]
async fn each_minute_runs_the_checks_that_are_due() {
    let db = test_db().await;
    let (mgr, events) = manager_with_events(&db);
    let (mgr, bus) = with_bus(&mgr);
    let stopped = record_event(&events, "PlaybackStopped");
    let (idle_id, _, _) = playing_session(&db, &mgr, "dev-tick-idle", Some(1), false).await;
    let (paused_id, _, _) = playing_session(&db, &mgr, "dev-tick-paused", Some(2), true).await;
    let pushes = listen(bus.as_ref(), &paused_id);
    let now = Utc::now();
    checked_in_at(&mgr, &idle_id, now - chrono::Duration::minutes(6)).await;
    checked_in_at(&mgr, &paused_id, now).await;
    paused_since(&mgr, &paused_id, now - chrono::Duration::hours(1)).await;
    let stops_sent = || {
        pushes
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| {
                serde_json::from_str::<serde_json::Value>(frame).unwrap()["MessageType"]
                    == "Playstate"
            })
            .count()
    };

    // Minute 4, no threshold: neither check runs.
    mgr.run_playback_checks_at(4, 0, chrono::TimeDelta::hours(24), now)
        .await;
    assert!(stopped.lock().unwrap().is_empty());
    assert_eq!(stops_sent(), 0);

    // Minute 4 with a threshold: only the inactive check.
    mgr.run_playback_checks_at(4, 30, chrono::TimeDelta::hours(24), now)
        .await;
    assert!(stopped.lock().unwrap().is_empty());
    assert_eq!(stops_sent(), 1);

    // Minute 5: the idle check too.
    mgr.run_playback_checks_at(5, 0, chrono::TimeDelta::hours(24), now)
        .await;
    assert_eq!(stopped.lock().unwrap().len(), 1);
    assert_eq!(stops_sent(), 1);
}

/// `CheckForInactiveSteams`: a session paused longer than
/// `InactiveSessionThreshold` minutes is sent a `Stop` at its position, as
/// from itself.
#[tokio::test]
async fn a_session_paused_past_the_threshold_is_told_to_stop() {
    let db = test_db().await;
    let (mgr, _) = manager_with_events(&db);
    let (mgr, bus) = with_bus(&mgr);
    let (session_id, _, user_id) = playing_session(&db, &mgr, "dev-paused", Some(42), true).await;
    let pushes = listen(bus.as_ref(), &session_id);
    let now = Utc::now();
    let playstates = || -> Vec<serde_json::Value> {
        pushes
            .lock()
            .unwrap()
            .iter()
            .map(|frame| serde_json::from_str::<serde_json::Value>(frame).unwrap())
            .filter(|frame| frame["MessageType"] == "Playstate")
            .collect()
    };

    // Paused nine minutes against a ten-minute threshold: nothing.
    paused_since(&mgr, &session_id, now - chrono::Duration::minutes(9)).await;
    mgr.check_for_inactive_streams(10, now).await;
    let found = playstates();
    assert!(found.is_empty(), "{found:?}");

    // Past it: one `Stop`, at the paused position, from the session's user.
    paused_since(&mgr, &session_id, now - chrono::Duration::minutes(11)).await;
    mgr.check_for_inactive_streams(10, now).await;
    let sent = playstates();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["Data"]["Command"], "Stop");
    assert_eq!(sent[0]["Data"]["SeekPositionTicks"], 42);
    assert_eq!(
        sent[0]["Data"]["ControllingUserId"],
        user_id.simple().to_string()
    );
}

/// Upstream's idle timer fires every five minutes; the one-minute loop runs
/// the idle check on every fifth tick.
#[test]
fn the_idle_check_runs_every_fifth_minute() {
    let due: Vec<u64> = (1..=12)
        .filter(|&minute| super::idle_check_due(minute))
        .collect();
    assert_eq!(due, [5, 10]);
}

/// A DTO service that records the options and user of each build and answers
/// with the bare item (id, name, runtime). It sets `MediaStreams` to an empty
/// list only when the options ask for it, so a test can tell the DTO's own
/// streams from those the session manager puts on.
#[derive(Default)]
struct RecordingDtoService {
    builds: Mutex<Vec<(DtoOptions, bool)>>,
}

impl RecordingDtoService {
    /// The options of every build so far.
    fn options(&self) -> Vec<DtoOptions> {
        self.builds
            .lock()
            .unwrap()
            .iter()
            .map(|(options, _)| options.clone())
            .collect()
    }
}

#[async_trait]
impl DtoService for RecordingDtoService {
    async fn get_base_item_dto(
        &self,
        _item: &BaseItemEntity,
        _options: &DtoOptions,
        _user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
    ) -> Result<BaseItemDto, ServiceError> {
        unreachable!("not reached from a NowPlayingItem build")
    }
    async fn get_base_item_dtos(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
        _owner_id: Option<Uuid>,
        _skip_visibility_check: bool,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        self.builds
            .lock()
            .unwrap()
            .push((options.clone(), user.is_some()));
        Ok(items
            .iter()
            .map(|row| BaseItemDto {
                id: Uuid::parse_str(&row.id).expect("item id"),
                name: row.name.clone(),
                run_time_ticks: row.run_time_ticks,
                media_streams: options
                    .contains_field(ferrofin_model::querying::ItemFields::MediaStreams)
                    .then(Vec::new),
                ..BaseItemDto::default()
            })
            .collect())
    }
}

/// A media-source manager over canned sources: the item's static sources and
/// the open live streams. It counts the static lookups, so a test can tell
/// that none was made.
struct CannedSources {
    static_sources: Vec<ferrofin_model::dto::MediaSourceInfo>,
    live_streams: Vec<ferrofin_model::dto::MediaSourceInfo>,
    static_lookups: Mutex<usize>,
}

#[async_trait]
impl ferrofin_traits::library::MediaSourceManager for CannedSources {
    async fn get_media_streams(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaStream>, ServiceError> {
        unreachable!("not reached from a NowPlayingItem build")
    }
    async fn get_media_attachments(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaAttachment>, ServiceError> {
        unreachable!("not reached from a NowPlayingItem build")
    }
    async fn get_playback_media_sources(
        &self,
        _item_id: Uuid,
        _user_id: Uuid,
        _allow_media_probe: bool,
        _enable_path_substitution: bool,
    ) -> Result<Vec<ferrofin_model::dto::MediaSourceInfo>, ServiceError> {
        unreachable!("not reached from a NowPlayingItem build")
    }
    async fn get_static_media_sources(
        &self,
        _item_id: Uuid,
        enable_path_substitution: bool,
        user_id: Option<Uuid>,
    ) -> Result<Vec<ferrofin_model::dto::MediaSourceInfo>, ServiceError> {
        // C# `GetMediaSource(…, enablePathSubstitution: false)` with no user.
        assert!(!enable_path_substitution);
        assert_eq!(user_id, None);
        *self.static_lookups.lock().unwrap() += 1;
        Ok(self.static_sources.clone())
    }
    async fn open_live_stream(
        &self,
        _request: &ferrofin_model::media_info::LiveStreamRequest,
    ) -> Result<ferrofin_model::dto::MediaSourceInfo, ServiceError> {
        unreachable!("not reached from a NowPlayingItem build")
    }
    async fn get_live_stream(
        &self,
        id: &str,
    ) -> Result<ferrofin_model::dto::MediaSourceInfo, ServiceError> {
        self.live_streams
            .iter()
            .find(|s| s.live_stream_id.as_deref() == Some(id))
            .cloned()
            .ok_or_else(|| ServiceError::NotFound(format!("live stream {id}")))
    }
    async fn close_live_stream(&self, _id: &str) -> Result<(), ServiceError> {
        Ok(())
    }
}

/// A source with one stream of `index` and the runtime `ticks`.
fn canned_source(
    id: &str,
    live_stream_id: Option<&str>,
    index: i32,
    ticks: Option<i64>,
) -> ferrofin_model::dto::MediaSourceInfo {
    ferrofin_model::dto::MediaSourceInfo {
        id: Some(id.to_owned()),
        live_stream_id: live_stream_id.map(str::to_owned),
        run_time_ticks: ticks,
        media_streams: vec![ferrofin_model::entities_media::MediaStream {
            index,
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// The runtime the seeded item itself carries, which no canned source has.
const ITEM_TICKS: i64 = 1_000;

/// What a session playing an item of `kind` shows as its `NowPlayingItem`
/// after a start report naming `media_source_id` and `live_stream_id`, and the
/// options of every DTO build. `wired` attaches the media-source manager. The
/// item's own source has stream 0 and 100 ticks, another version's has
/// stream 1 and 200 ticks, and the open live stream `live-1` has stream 2 and
/// no runtime.
async fn now_playing_after(
    kind: BaseItemKind,
    media_source_id: Option<&str>,
    live_stream_id: Option<&str>,
    wired: bool,
) -> (Option<BaseItemDto>, Vec<DtoOptions>, usize) {
    use ferrofin_model::session::PlaybackStartInfo;

    let db = test_db().await;
    let config: Arc<dyn ServerConfigurationManager> = Arc::new(FixedConfig {
        config: default_server_configuration(),
    });
    let dtos = Arc::new(RecordingDtoService::default());
    let item_id = Uuid::new_v4();
    let sources = Arc::new(CannedSources {
        static_sources: vec![
            canned_source(&item_id.simple().to_string(), None, 0, Some(100)),
            canned_source("5d2c5a3e9b8f4c1aa0e1d2c3b4a59687", None, 1, Some(200)),
        ],
        live_streams: vec![canned_source("live-source", Some("live-1"), 2, None)],
        static_lookups: Mutex::new(0),
    });
    let mut mgr = FerrofinSessionManager::new(
        Arc::new(FerrofinUserManager::new(db.clone())),
        Arc::new(FerrofinDeviceManager::new(db.clone())),
        Arc::new(FerrofinUserDataManager::new(db.clone(), config)),
        library_manager(&db),
        Arc::clone(&dtos) as Arc<dyn DtoService>,
        Arc::new(FerrofinEventManager::new()) as Arc<dyn ferrofin_traits::events::EventManager>,
        db.clone(),
        "server-1".to_owned(),
    );
    if wired {
        mgr = mgr.with_media_sources(
            Arc::clone(&sources) as Arc<dyn ferrofin_traits::library::MediaSourceManager>
        );
    }

    crate::test_support::seed_item(&db, item_id, kind).await;
    let mut row = crate::test_support::fetch_item(&db, item_id).await;
    row.run_time_ticks = Some(ITEM_TICKS);
    crate::test_support::save_item(&db, &row).await;
    let user = seed_named_user(&db, Uuid::new_v4(), "watcher").await;
    let session = mgr
        .log_session_activity("Web", "1.0", "dev-now-playing", "TV", "e", Some(&user))
        .await
        .unwrap();
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: session.id.clone(),
        item_id,
        media_source_id: media_source_id.map(str::to_owned),
        live_stream_id: live_stream_id.map(str::to_owned),
        ..PlaybackStartInfo::default()
    })
    .await
    .unwrap();

    let listed = mgr
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    let item = listed.into_iter().next().unwrap().now_playing_item;
    if let Some(item) = &item {
        assert_eq!(item.id, item_id);
    }
    let lookups = *sources.static_lookups.lock().unwrap();
    let built_for_user = dtos.builds.lock().unwrap().iter().any(|(_, user)| *user);
    assert!(!built_for_user, "C# GetItemInfo builds with no user");
    (item, dtos.options(), lookups)
}

/// The indices of the streams a `NowPlayingItem` carries, `None` when it has
/// no `MediaStreams` at all.
fn stream_indices(item: &BaseItemDto) -> Option<Vec<i32>> {
    item.media_streams
        .as_ref()
        .map(|streams| streams.iter().map(|s| s.index).collect())
}

/// C# `SessionManager.GetItemInfo` builds a session's `NowPlayingItem` from
/// every field but this list, with no program recording info, then puts the
/// reported media source's streams on it. `UpdateNowPlayingItem` gives it
/// that source's runtime.
#[tokio::test]
async fn the_now_playing_item_is_upstreams_trimmed_item_info() {
    use ferrofin_model::querying::ItemFields;

    let (item, options, _) = now_playing_after(
        BaseItemKind::Movie,
        Some("5D2C5A3E-9B8F-4C1A-A0E1-D2C3B4A59687"),
        None,
        true,
    )
    .await;
    let item = item.expect("a NowPlayingItem");

    // `GetItemInfo`'s removals, verbatim (`People` is removed twice upstream).
    let removed = [
        ItemFields::CanDelete,
        ItemFields::CanDownload,
        ItemFields::ChildCount,
        ItemFields::CustomRating,
        ItemFields::DateLastMediaAdded,
        ItemFields::DateLastRefreshed,
        ItemFields::DateLastSaved,
        ItemFields::DisplayPreferencesId,
        ItemFields::Etag,
        ItemFields::ItemCounts,
        ItemFields::MediaSourceCount,
        ItemFields::MediaStreams,
        ItemFields::MediaSources,
        ItemFields::People,
        ItemFields::PlayAccess,
        ItemFields::People,
        ItemFields::ProductionLocations,
        ItemFields::RecursiveItemCount,
        ItemFields::RemoteTrailers,
        ItemFields::SeasonUserData,
        ItemFields::Settings,
        ItemFields::SortName,
        ItemFields::Tags,
    ];
    let expected: Vec<ItemFields> = DtoOptions::all_fields()
        .into_iter()
        .filter(|field| !removed.contains(field))
        .collect();
    assert_eq!(options.len(), 1, "one build per playing session");
    assert_eq!(options[0].fields, expected);
    assert!(!options[0].add_program_recording_info);
    let defaults = DtoOptions::default();
    assert_eq!(options[0].image_types, defaults.image_types);
    assert_eq!(options[0].image_type_limit, defaults.image_type_limit);
    assert!(options[0].enable_images && options[0].enable_user_data);

    // The named version, matched in any spelling of its guid.
    assert_eq!(stream_indices(&item), Some(vec![1]));
    assert_eq!(item.run_time_ticks, Some(200));
}

/// Which media source the item shows (C# `MediaSourceManager.GetMediaSource`
/// from `UpdateNowPlayingItem`): an open live stream wins; an empty
/// `MediaSourceId` is the item's own id; an id naming no source, an item that
/// is not `IHasMediaSources` (a book) and a manager without media sources
/// show none, and keep the item's own runtime.
#[rstest::rstest]
#[case::named(BaseItemKind::Movie, Some("5d2c5a3e9b8f4c1aa0e1d2c3b4a59687"), None, true, Some(vec![1]), Some(200), 1)]
#[case::none_named(BaseItemKind::Movie, None, None, true, Some(vec![0]), Some(100), 1)]
#[case::empty_named(BaseItemKind::Episode, Some(""), None, true, Some(vec![0]), Some(100), 1)]
#[case::unknown(
    BaseItemKind::Movie,
    Some("no-such-source"),
    None,
    true,
    None,
    Some(ITEM_TICKS),
    1
)]
#[case::live_stream(BaseItemKind::Movie, Some("ignored"), Some("live-1"), true, Some(vec![2]), None, 0)]
#[case::closed_live_stream(
    BaseItemKind::Movie,
    None,
    Some("live-9"),
    true,
    None,
    Some(ITEM_TICKS),
    0
)]
#[case::audio(BaseItemKind::Audio, None, None, true, Some(vec![0]), Some(100), 1)]
#[case::book(BaseItemKind::Book, None, None, true, None, Some(ITEM_TICKS), 0)]
#[case::not_wired(BaseItemKind::Movie, None, None, false, None, Some(ITEM_TICKS), 0)]
#[tokio::test]
async fn the_now_playing_item_shows_the_reported_media_source(
    #[case] kind: BaseItemKind,
    #[case] media_source_id: Option<&str>,
    #[case] live_stream_id: Option<&str>,
    #[case] wired: bool,
    #[case] streams: Option<Vec<i32>>,
    #[case] ticks: Option<i64>,
    #[case] static_lookups: usize,
) {
    let (item, _, lookups) = now_playing_after(kind, media_source_id, live_stream_id, wired).await;
    let item = item.expect("a NowPlayingItem");
    assert_eq!(stream_indices(&item), streams);
    assert_eq!(item.run_time_ticks, ticks);
    assert_eq!(lookups, static_lookups);
}

/// What a session request reads from its device: only the request that
/// creates the session reads it.
mod device_reads;

/// The session's `NowPlayingItem`, built once per item by the first listing
/// after the report that names it, and the session summaries that read it.
mod now_playing_item;

/// The idle-session sweep: socketless sessions that play nothing end after
/// the idle window, and their devices' capabilities stay.
mod idle_eviction;

/// Which live streams the holder map keeps sessions for.
mod live_stream_holders;

/// The session's play state, queue, transcoding info and now-viewing item.
mod play_state;

/// What a playback report reads from the library.
mod report_reads;

/// The item a playback event carries for its consumers.
mod playback_events;

/// A playing session's position between its client's reports.
mod automatic_progress;

mod postgres;
/// The session DTO members that do not follow the playback state.
mod session_dto;
