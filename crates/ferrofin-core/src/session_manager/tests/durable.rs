//! `HA-01`: on PostgreSQL the session pool is `FerrofinSessions` rows, so a
//! session survives the pod that created it, a reconnect lands on the same id,
//! admission is serialised per user across pods, an owner heartbeat lapses
//! without deleting the row, and an idle window that lapses makes the session
//! invisible at once and then swept (with its live-stream pairings).
//!
//! The proof needs a real PostgreSQL server (`FERROFIN_TEST_DATABASE_URL`);
//! without one it returns early, like the other PostgreSQL legs.

use std::sync::Arc;
use std::time::Duration;

use ferrofin_db::cluster_sessions;
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_traits::library::UserManager as _;
use ferrofin_traits::session::SessionManager;
use ferrofin_traits::session_bus::SessionMessageBus;
use uuid::Uuid;

use super::{manager, seed_named_user, set_permission};
use ferrofin_db::enums::PermissionKind;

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

    // The idle deadline was refreshed from the database clock, not left at 0.
    let mut connection = db_b.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("read row")
        .expect("row present");
    assert!(row.expires_at_ms > row.last_activity_at_ms.saturating_sub(1));
    assert!(row.heartbeat_at_ms > 0);
    drop(connection);

    // The idle window lapses (injected, never slept): invisible at once.
    let mut transaction = db_b.begin_row_write().await.expect("begin");
    let mut record = cluster_sessions::by_id(&mut transaction, &id)
        .await
        .expect("read row")
        .expect("row present");
    record.expires_at_ms = 0;
    let updated = cluster_sessions::update(&mut transaction, &record, record.row_version)
        .await
        .expect("expire")
        .expect("updated");
    assert_eq!(updated.row_version, record.row_version + 1);
    transaction.commit().await.expect("commit");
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
async fn ha_01_owner_lapse_keeps_the_session_and_sweep_releases_live_streams() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test = server.migrated().await;
    let db = test.open().await;
    let other = test.open().await;

    // A manager with a live socket: its request claims ownership.
    let bus = Arc::new(crate::FerrofinSessionMessageBus::new());
    let bus_trait: Arc<dyn SessionMessageBus> = bus.clone();
    let pod_a = Arc::new(manager(&db).as_ref().clone().with_session_bus(bus_trait));
    let user = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let session = pod_a
        .log_session_activity("Web", "1.0", "dev-owner", "TV", "e", Some(&user))
        .await
        .expect("login");
    let id = session.id.expect("session id");
    bus.register(id.clone(), Box::new(|_| {}));
    pod_a
        .log_session_activity("Web", "1.0", "dev-owner", "TV", "e", Some(&user))
        .await
        .expect("activity with socket");

    let mut connection = db.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("read row")
        .expect("row");
    assert!(row.owner_instance_id.is_some(), "owner claimed");
    assert!(row.owner_expires_at_ms > 0, "owner deadline set");
    drop(connection);

    // A live-stream pairing for this session.
    let mut transaction = db.begin_row_write().await.expect("begin");
    cluster_sessions::add_live_stream_session(&mut transaction, "live-1", &id, "play-1")
        .await
        .expect("pair");
    transaction.commit().await.expect("commit");

    // The owner heartbeat lapses, independently of the row.
    let mut transaction = db.begin_row_write().await.expect("begin");
    let mut record = cluster_sessions::by_id(&mut transaction, &id)
        .await
        .expect("read row")
        .expect("row");
    record.owner_expires_at_ms = 0;
    cluster_sessions::update(&mut transaction, &record, record.row_version)
        .await
        .expect("expire owner")
        .expect("updated");
    transaction.commit().await.expect("commit");

    // Another pod's sweep clears the owner, not the session.
    let pod_b = manager(&other);
    pod_b.sweep_sessions().await;
    let mut connection = other.pool().acquire().await.expect("acquire");
    let row = cluster_sessions::by_id(&mut connection, &id)
        .await
        .expect("read row")
        .expect("the row lives until its idle window");
    assert_eq!(row.owner_instance_id, None);
    assert_eq!(row.owner_expires_at_ms, 0);
    assert_eq!(row.socket_count, 0);
    drop(connection);

    // Once the idle window lapses the sweep removes the row and its live-stream
    // pairings.
    let mut transaction = other.begin_row_write().await.expect("begin");
    let mut record = cluster_sessions::by_id(&mut transaction, &id)
        .await
        .expect("read row")
        .expect("row");
    record.expires_at_ms = 0;
    cluster_sessions::update(&mut transaction, &record, record.row_version)
        .await
        .expect("expire")
        .expect("updated");
    transaction.commit().await.expect("commit");
    pod_b.sweep_sessions().await;
    let mut connection = other.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::count_all(&mut connection)
            .await
            .expect("count"),
        0
    );
    assert!(
        cluster_sessions::live_streams_for_session(&mut connection, &id)
            .await
            .expect("pairings")
            .is_empty(),
        "the sweep released the expired session's live-stream pairings"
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
    let call = |pod: Arc<super::FerrofinSessionManager>,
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
            .all(|error| matches!(error, ferrofin_traits::error::ServiceError::Forbidden(_))),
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
