//! `HA-01`: on PostgreSQL the session pool is `FerrofinSessions` rows, so a
//! session survives the pod that created it, a reconnect lands on the same id,
//! admission is serialised per user across pods, sockets own and heartbeat the
//! row, expiry/conflicts are database-clock and conflict-safe, and the sweep
//! cleans up rows, live-stream pairings and `SessionEnded` independently of
//! the local pool.
//!
//! The proof needs a real PostgreSQL server (`FERROFIN_TEST_DATABASE_URL`);
//! without one it returns early, like the other PostgreSQL legs.

use std::sync::Arc;
use std::time::Duration;

use ferrofin_db::cluster_sessions::{self, SessionRecord};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::{Database, enums::PermissionKind};
use ferrofin_model::session::PlaybackStartInfo;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{MediaSourceManager, UserManager as _};
use ferrofin_traits::session::{AuthenticationRequest, SessionManager};
use ferrofin_traits::session_bus::SessionMessageBus;
use uuid::Uuid;

use super::super::super::FerrofinSessionManager;
use super::super::{
    RecordingMediaSources, manager, manager_with_events, record_event, seed_named_user,
    set_permission,
};

const IDLE_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

async fn expire_column(db: &Database, id: &str, apply: impl FnOnce(&mut SessionRecord)) {
    let mut transaction = db.begin_row_write().await.expect("begin");
    let mut record = cluster_sessions::by_id_any(&mut transaction, id)
        .await
        .expect("read row")
        .expect("row present");
    let version = record.row_version;
    apply(&mut record);
    cluster_sessions::update(&mut transaction, &record, version)
        .await
        .expect("update row")
        .expect("row version matched");
    transaction.commit().await.expect("commit");
}

#[tokio::test]
async fn ha_01_sessions_survive_a_pod_restart() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;

    // Pod A serves a request, creating the session row.
    let pod_a = manager(&db_a);
    let user = seed_named_user(&db_a, Uuid::new_v4(), "alice").await;
    let first = pod_a
        .log_session_activity("Web", "1.0", "dev-ha", "Chrome", "1.2.3.4", Some(&user))
        .await
        .expect("first request");
    let id = first.id.clone().expect("session id");
    assert_ne!(id, "");

    // Pod A dies: its process memory and pools are gone. Pod B never served a
    // request for this client.
    drop(pod_a);
    db_a.close().await;
    let pod_b = manager(&db_b);
    let listed = pod_b
        .get_sessions(Uuid::nil(), None, None, None, true)
        .await
        .expect("listing");
    assert!(
        listed
            .iter()
            .any(|session| session.id.as_deref() == Some(id.as_str())),
        "the session survived the pod that created it: {listed:?}"
    );

    // The client reconnects to another pod: the same key, the same id.
    let again = pod_b
        .log_session_activity("Web", "1.0", "dev-ha", "Chrome", "1.2.3.4", Some(&user))
        .await
        .expect("reconnect");
    assert_eq!(
        again.id.as_deref(),
        Some(id.as_str()),
        "a reconnect reuses the session id"
    );

    // Deadlines come from the database clock: activity == heartbeat, expiry is
    // exactly one idle window later, and all of it is near the database now.
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("read row")
        .expect("row present");
    let db_now = cluster_sessions::database_now_ms(&mut connection)
        .await
        .expect("database clock");
    assert!((row.last_activity_at_ms - db_now).abs() < 5_000);
    assert_eq!(row.heartbeat_at_ms, row.last_activity_at_ms);
    assert_eq!(
        row.expires_at_ms,
        row.last_activity_at_ms + IDLE_WINDOW_MS,
        "the idle deadline is the database-clock activity plus the window"
    );
    drop(connection);

    // The idle window lapses (injected, never slept): invisible at once.
    expire_column(&db_b, &id, |record| record.expires_at_ms = 0).await;
    assert!(
        pod_b
            .get_sessions(Uuid::nil(), None, None, None, true)
            .await
            .expect("listing")
            .is_empty(),
        "an expired session is invisible before the sweep"
    );

    // The sweep deletes the row and runs the end-of-session cleanup.
    pod_b.sweep_sessions().await;
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::count_all(&mut connection)
            .await
            .expect("count"),
        0,
        "the sweep removed the row"
    );
}

#[tokio::test]
async fn ha_01_concurrent_first_contact_with_different_casing_keeps_one_id() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let user = seed_named_user(&db_a, Uuid::new_v4(), "case-user").await;

    let pod_a = manager(&db_a);
    let pod_b = manager(&db_b);
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let call = |pod: Arc<FerrofinSessionManager>,
                app: &'static str,
                user: ferrofin_db::entities::users::UserEntity,
                gate: Arc<tokio::sync::Barrier>| async move {
        gate.wait().await;
        pod.log_session_activity(app, "1.0", "dev-case", "TV", "e", Some(&user))
            .await
    };
    let (a, b) = tokio::join!(
        call(Arc::clone(&pod_a), "Web", user.clone(), Arc::clone(&gate)),
        call(Arc::clone(&pod_b), "web", user.clone(), Arc::clone(&gate))
    );
    let a = a.expect("first pod");
    let b = b.expect("second pod");
    assert_eq!(a.id, b.id, "one row, one session id across pods and casing");
    let mut connection = db_a.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::count_all(&mut connection)
            .await
            .expect("count"),
        1
    );
    let row = cluster_sessions::live(&mut connection)
        .await
        .expect("live")
        .into_iter()
        .next()
        .expect("row");
    assert_eq!(Some(row.id), a.id);
}

#[tokio::test]
async fn ha_01_owner_claim_release_heartbeat_and_two_pod_takeover() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let user = seed_named_user(&db_a, Uuid::new_v4(), "owner").await;

    let bus_a = Arc::new(crate::FerrofinSessionMessageBus::new());
    let pod_a = Arc::new(
        manager(&db_a)
            .as_ref()
            .clone()
            .with_session_bus(bus_a.clone() as Arc<dyn SessionMessageBus>),
    );
    let id = pod_a
        .log_session_activity("Web", "1.0", "dev-owner", "TV", "e", Some(&user))
        .await
        .expect("login")
        .id
        .expect("id");
    bus_a.register(id.clone(), Box::new(|_| {}));

    pod_a.session_socket_opened(&id, 1).await.expect("open one");
    let mut connection = db_a.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    let owner_a = row.owner_instance_id.clone().expect("owner claimed");
    assert_eq!(row.socket_count, 1);
    assert!(row.owner_expires_at_ms > row.heartbeat_at_ms.saturating_sub(1));
    drop(connection);

    pod_a.session_socket_opened(&id, 2).await.expect("open two");
    pod_a
        .session_socket_closed(&id, 1)
        .await
        .expect("close one");
    let mut connection = db_a.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    assert_eq!(row.socket_count, 1);
    assert_eq!(row.owner_instance_id.as_deref(), Some(owner_a.as_str()));
    drop(connection);

    // Pod B also holds a live socket: the existing owner stays while valid.
    let bus_b = Arc::new(crate::FerrofinSessionMessageBus::new());
    let pod_b = Arc::new(
        manager(&db_b)
            .as_ref()
            .clone()
            .with_session_bus(bus_b.clone() as Arc<dyn SessionMessageBus>),
    );
    bus_b.register(id.clone(), Box::new(|_| {}));
    pod_b
        .session_socket_opened(&id, 3)
        .await
        .expect("pod b socket");
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    assert_eq!(row.owner_instance_id.as_deref(), Some(owner_a.as_str()));
    assert_eq!(row.socket_count, 2);
    drop(connection);

    // The owner lapses; pod B's heartbeat takes over without losing the
    // existing second socket's count.
    expire_column(&db_b, &id, |record| record.owner_expires_at_ms = 0).await;
    pod_b.heartbeat_sessions().await.expect("heartbeat");
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row lives until idle expiry");
    let owner_b = row.owner_instance_id.clone().expect("new owner");
    assert_ne!(owner_b, owner_a, "pod B took ownership after the lapse");
    assert_eq!(
        row.socket_count, 2,
        "takeover preserves the existing socket count"
    );
    assert!(row.owner_expires_at_ms > 0);
    drop(connection);

    // The old owner closing its last socket decrements the count but does not
    // clear pod B's ownership; pod B's last close clears both.
    pod_a.session_socket_closed(&id, 2).await.expect("close a");
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    assert_eq!(row.owner_instance_id.as_deref(), Some(owner_b.as_str()));
    assert_eq!(row.socket_count, 1);
    drop(connection);
    pod_b.session_socket_closed(&id, 3).await.expect("close b");
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    assert_eq!(row.owner_instance_id, None);
    assert_eq!(row.socket_count, 0);
}

#[tokio::test]
async fn ha_01_sweep_publishes_session_ended_and_closes_its_live_stream() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db = test.open().await;
    let other = test.open().await;
    let sources = RecordingMediaSources::opened(&["live-sweep"]);
    let user = seed_named_user(&db, Uuid::new_v4(), "viewer").await;

    let pod_a = manager(&db);
    let session = pod_a
        .log_session_activity("Web", "1.0", "dev-sweep", "TV", "e", Some(&user))
        .await
        .expect("login");
    let id = session.id.expect("id");
    pod_a
        .on_playback_start(&PlaybackStartInfo {
            session_id: Some(id.clone()),
            item_id: Uuid::nil(),
            live_stream_id: Some("live-sweep".to_owned()),
            play_session_id: Some("play-sweep".to_owned()),
            ..PlaybackStartInfo::default()
        })
        .await
        .expect("start");
    let mut connection = db.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::live_stream_sessions(&mut connection, "live-sweep")
            .await
            .expect("pairings")
            .len(),
        1,
        "a report on one pod records the cluster-wide pairing"
    );
    drop(connection);

    expire_column(&db, &id, |record| record.expires_at_ms = 0).await;

    // Pod B never loaded this session into memory before the sweep.
    let (pod_b_impl, events_b) = manager_with_events(&other);
    let pod_b = Arc::new(
        pod_b_impl
            .as_ref()
            .clone()
            .with_media_sources(sources.clone() as Arc<dyn MediaSourceManager>),
    );
    let ended = record_event(&events_b, "SessionEnded");
    pod_b.sweep_sessions().await;

    let ended = ended.lock().expect("events").clone();
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0]["Id"], id.as_str());
    assert!(
        sources
            .closed
            .lock()
            .expect("closed")
            .iter()
            .any(|closed| closed == "live-sweep"),
        "the emptied live stream was closed"
    );
    let mut connection = other.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::count_all(&mut connection)
            .await
            .expect("count"),
        0
    );
    assert_eq!(
        cluster_sessions::live_stream_sessions(&mut connection, "live-sweep")
            .await
            .expect("pairings")
            .len(),
        0
    );
}

#[tokio::test]
async fn ha_01_database_failure_fails_closed_and_never_resurrects() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let user = seed_named_user(&db_a, Uuid::new_v4(), "failing").await;
    let pod_a = manager(&db_a);
    let pod_b = manager(&db_b);
    let id = pod_a
        .log_session_activity("Web", "1.0", "dev-fail", "TV", "e", Some(&user))
        .await
        .expect("login")
        .id
        .expect("id");
    // Pod B has the session in its local pool.
    assert_eq!(
        pod_b
            .get_sessions(Uuid::nil(), None, None, None, true)
            .await
            .expect("listing")
            .len(),
        1
    );

    // A refresh failure is returned, not hidden behind the local pool.
    db_b.pool().close().await;
    assert!(
        pod_b
            .get_sessions(Uuid::nil(), None, None, None, true)
            .await
            .is_err()
    );

    // Closing pod B's writer as well makes every session write fail closed;
    // none may answer from the local pool or write stale state back.
    db_b.writer().close().await;
    assert!(matches!(
        pod_b
            .log_session_activity("Web", "1.0", "dev-fail", "TV", "e", Some(&user))
            .await,
        Err(ServiceError::Db(_) | ServiceError::Backend(_))
    ));
    db_b.close().await;

    // Pod A deletes the row; pod B's failed request must not have recreated it.
    pod_a
        .report_session_ended(&id)
        .await
        .expect("delete session");
    let mut connection = db_a.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::count_all(&mut connection)
            .await
            .expect("count"),
        0,
        "a failed pod B request never resurrected the deleted row"
    );
}

#[tokio::test]
async fn ha_01_cross_pod_live_stream_report_is_recorded_and_released() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let user = seed_named_user(&db_a, Uuid::new_v4(), "streamer").await;
    let pod_a = manager(&db_a);
    let pod_b = manager(&db_b);
    let id = pod_a
        .log_session_activity("Web", "1.0", "dev-stream", "TV", "e", Some(&user))
        .await
        .expect("login")
        .id
        .expect("id");

    // Pod B has no local media-sources knowledge of this stream, yet the
    // pairing is still recorded cluster-wide.
    pod_b
        .on_playback_start(&PlaybackStartInfo {
            session_id: Some(id.clone()),
            item_id: Uuid::nil(),
            live_stream_id: Some("remote-stream".to_owned()),
            play_session_id: Some("play-remote".to_owned()),
            ..PlaybackStartInfo::default()
        })
        .await
        .expect("start on pod B");
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::live_stream_sessions(&mut connection, "remote-stream")
            .await
            .expect("pairings")
            .len(),
        1
    );
    drop(connection);

    pod_b
        .close_live_stream_if_needed("remote-stream", &id)
        .await
        .expect("release");
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::live_stream_sessions(&mut connection, "remote-stream")
            .await
            .expect("pairings")
            .len(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ha_01_admission_is_serialised_per_user_across_pods() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;

    let user = seed_named_user(&db_a, Uuid::new_v4(), "capped").await;
    let user_id = Uuid::parse_str(&user.id).expect("user id");
    let users = crate::user_manager::FerrofinUserManager::new(db_a.clone());
    users
        .update_policy(
            user_id,
            &ferrofin_model::users::UserPolicy {
                max_active_sessions: 1,
                ..ferrofin_model::users::UserPolicy::default()
            },
        )
        .await
        .expect("cap sessions");
    set_permission(&db_a, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .expect("permission");
    let user = users
        .get_user_by_id(user_id)
        .await
        .expect("fetch user")
        .expect("user row");

    let pod_a = manager(&db_a);
    let pod_b = manager(&db_b);
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let call = |pod: Arc<FerrofinSessionManager>,
                device: &'static str,
                user: ferrofin_db::entities::users::UserEntity,
                gate: Arc<tokio::sync::Barrier>| async move {
        gate.wait().await;
        pod.log_session_activity("Web", "1.0", device, "TV", "e", Some(&user))
            .await
    };
    let (a, b) = tokio::join!(
        call(Arc::clone(&pod_a), "dev-a", user.clone(), Arc::clone(&gate)),
        call(Arc::clone(&pod_b), "dev-b", user.clone(), Arc::clone(&gate))
    );
    let admitted = usize::from(a.is_ok()) + usize::from(b.is_ok());
    assert_eq!(
        admitted, 1,
        "MaxActiveSessions = 1 admits one session across pods"
    );
    let rejected = [a, b]
        .into_iter()
        .filter_map(Result::err)
        .collect::<Vec<_>>();
    assert!(
        rejected
            .iter()
            .all(|error| matches!(error, ServiceError::Forbidden(_))),
        "{rejected:?}"
    );

    // Poll until only one live session is visible from either pod (no sleep
    // assumptions beyond the bounded timeout).
    let listed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let sessions = pod_a
                .get_sessions(Uuid::nil(), None, None, None, true)
                .await
                .expect("listing");
            if sessions.len() == 1 {
                return sessions;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("one live session");
    assert_eq!(listed.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ha_01_authentication_admission_is_serialised_across_pods() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let user = seed_named_user(&db_a, Uuid::new_v4(), "auth-capped").await;
    let user_id = Uuid::parse_str(&user.id).expect("user id");
    let users = crate::user_manager::FerrofinUserManager::new(db_a.clone());
    users
        .update_policy(
            user_id,
            &ferrofin_model::users::UserPolicy {
                max_active_sessions: 1,
                ..ferrofin_model::users::UserPolicy::default()
            },
        )
        .await
        .expect("cap");
    set_permission(&db_a, &user.id, PermissionKind::EnableAllDevices, true)
        .await
        .expect("permission");

    let pod_a = manager(&db_a);
    let pod_b = manager(&db_b);
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let call = |pod: Arc<FerrofinSessionManager>,
                device: &'static str,
                gate: Arc<tokio::sync::Barrier>| async move {
        gate.wait().await;
        pod.authenticate_direct(&AuthenticationRequest {
            user_id: Some(user_id),
            app: Some("Web".to_owned()),
            app_version: Some("1.0".to_owned()),
            device_id: Some(device.to_owned()),
            device_name: Some("TV".to_owned()),
            ..AuthenticationRequest::default()
        })
        .await
    };
    let (a, b) = tokio::join!(
        call(Arc::clone(&pod_a), "auth-dev-a", Arc::clone(&gate)),
        call(Arc::clone(&pod_b), "auth-dev-b", Arc::clone(&gate))
    );
    let admitted = usize::from(a.is_ok()) + usize::from(b.is_ok());
    assert_eq!(admitted, 1, "one authentication is admitted across pods");
    let rejected = [a, b]
        .into_iter()
        .filter_map(Result::err)
        .collect::<Vec<_>>();
    assert!(
        rejected
            .iter()
            .all(|error| matches!(error, ServiceError::Forbidden(_))),
        "{rejected:?}"
    );
}

#[tokio::test]
async fn ha_01_owner_closing_while_other_pod_holds_a_socket_transfers_ownership() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let user = seed_named_user(&db_a, Uuid::new_v4(), "transfer").await;

    let bus_a = Arc::new(crate::FerrofinSessionMessageBus::new());
    let pod_a = Arc::new(
        manager(&db_a)
            .as_ref()
            .clone()
            .with_session_bus(bus_a.clone() as Arc<dyn SessionMessageBus>),
    );
    let id = pod_a
        .log_session_activity("Web", "1.0", "dev-transfer", "TV", "e", Some(&user))
        .await
        .expect("login")
        .id
        .expect("id");
    let token_a = bus_a.register(id.clone(), Box::new(|_| {}));
    pod_a.session_socket_opened(&id, 11).await.expect("a opens");

    let bus_b = Arc::new(crate::FerrofinSessionMessageBus::new());
    let pod_b = Arc::new(
        manager(&db_b)
            .as_ref()
            .clone()
            .with_session_bus(bus_b.clone() as Arc<dyn SessionMessageBus>),
    );
    assert_eq!(
        pod_b
            .get_sessions(Uuid::nil(), None, None, None, true)
            .await
            .expect("list")
            .len(),
        1
    );
    bus_b.register(id.clone(), Box::new(|_| {}));
    pod_b.session_socket_opened(&id, 22).await.expect("b opens");

    pod_a
        .session_socket_closed(&id, 11)
        .await
        .expect("a closes");
    bus_a.unregister(&id, token_a);
    pod_a.heartbeat_sessions().await.expect("a heartbeat");
    let mut connection = db_a.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    assert_eq!(row.owner_instance_id, None);
    assert_eq!(row.socket_count, 1);
    drop(connection);

    pod_b.heartbeat_sessions().await.expect("b heartbeat");
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    assert!(row.owner_instance_id.is_some());
    assert_eq!(row.socket_count, 1);
}

#[tokio::test]
async fn ha_01_unopened_or_stale_socket_close_cannot_release_the_owner() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db_a = test.open().await;
    let db_b = test.open().await;
    let user = seed_named_user(&db_a, Uuid::new_v4(), "stale").await;
    let bus = Arc::new(crate::FerrofinSessionMessageBus::new());
    let pod_a = Arc::new(
        manager(&db_a)
            .as_ref()
            .clone()
            .with_session_bus(bus.clone() as Arc<dyn SessionMessageBus>),
    );
    let pod_b = manager(&db_b);
    let id = pod_a
        .log_session_activity("Web", "1.0", "dev-stale", "TV", "e", Some(&user))
        .await
        .expect("login")
        .id
        .expect("id");
    bus.register(id.clone(), Box::new(|_| {}));
    pod_a.session_socket_opened(&id, 7).await.expect("open");

    // A close for a token never opened on this manager leaves the row alone.
    pod_b
        .session_socket_closed(&id, 999)
        .await
        .expect("no-op close");
    pod_a
        .session_socket_closed(&id, 999)
        .await
        .expect("no-op close");
    let mut connection = db_a.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    assert!(row.owner_instance_id.is_some());
    assert_eq!(row.socket_count, 1);
    drop(connection);

    // End and recreate the same session id on the same pod: the old socket's
    // token cannot decrement the recreated row.
    pod_a.report_session_ended(&id).await.expect("end");
    let recreated = pod_a
        .log_session_activity("Web", "1.0", "dev-stale", "TV", "e", Some(&user))
        .await
        .expect("recreate")
        .id
        .expect("id");
    assert_eq!(recreated, id);
    bus.register(id.clone(), Box::new(|_| {}));
    pod_a.session_socket_opened(&id, 8).await.expect("new open");
    pod_a
        .session_socket_closed(&id, 7)
        .await
        .expect("stale close");
    let mut connection = db_a.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("row")
        .expect("row");
    assert!(row.owner_instance_id.is_some());
    assert_eq!(row.socket_count, 1);
}

#[tokio::test]
async fn ha_01_refresh_keeps_the_newer_stored_playback_position() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db = test.open().await;
    let user = seed_named_user(&db, Uuid::new_v4(), "position").await;
    let pod = manager(&db);
    let id = pod
        .log_session_activity("Web", "1.0", "dev-position", "TV", "e", Some(&user))
        .await
        .expect("login")
        .id
        .expect("id");
    pod.on_playback_start(&PlaybackStartInfo {
        session_id: Some(id.clone()),
        item_id: Uuid::nil(),
        item: Some(ferrofin_model::dto::BaseItemDto::default()),
        position_ticks: Some(111),
        ..PlaybackStartInfo::default()
    })
    .await
    .expect("start");
    // Another pod advanced the stored position; this pod still holds 111.
    expire_column(&db, &id, |record| {
        record.last_playback_check_in_position_ticks = Some(222);
    })
    .await;
    let session = pod
        .get_session_snapshot(&id)
        .await
        .expect("refresh snapshot");
    assert_eq!(
        session.last_playback_check_in_position_ticks,
        Some(222),
        "the stored row's newer position wins over the stale local value"
    );
}
