//! The HA session tables' SQL (`ferrofin_db::cluster_sessions`), on the test
//! database (`test_db()` is SQLite by default, and PostgreSQL when the suite
//! names a server).

use ferrofin_db::cluster_sessions::{self, LiveStreamSessionRecord, SessionRecord};
use ferrofin_db::test_support::test_db;

fn session(id: &str, key: &str) -> SessionRecord {
    SessionRecord {
        id: id.to_owned(),
        session_key: key.to_owned(),
        user_id: None,
        user_name: None,
        client: Some("Web".to_owned()),
        device_id: "dev-1".to_owned(),
        device_name: Some("Chrome".to_owned()),
        application_version: Some("1.0".to_owned()),
        remote_end_point: Some("127.0.0.1".to_owned()),
        server_id: Some("server-1".to_owned()),
        owner_instance_id: None,
        owner_expires_at_ms: 0,
        socket_count: 0,
        capabilities: "{}".to_owned(),
        play_state: "{}".to_owned(),
        now_playing_item_id: None,
        now_playing_item: None,
        now_viewing_item: None,
        playlist_item_id: None,
        now_playing_queue: "[]".to_owned(),
        transcoding_info: None,
        additional_users: "[]".to_owned(),
        user_primary_image_tag: None,
        has_custom_device_name: 0,
        is_playing: 0,
        last_activity_at_ms: 1_000,
        last_playback_check_in_at_ms: 0,
        last_playback_check_in_position_ticks: None,
        last_paused_at_ms: None,
        heartbeat_at_ms: 1_000,
        expires_at_ms: 9_999_999_999_999,
        row_version: 0,
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one linear scenario over the session SQL
async fn sessions_upsert_touch_update_and_expire() {
    let db = test_db().await;
    let mut record = session("id-1", "webdev-1");
    record.user_id = Some("01234567-89AB-CDEF-0123-456789ABCDEF".to_owned());

    let client = {
        let mut tx = db.begin_row_write().await.expect("begin");
        let inserted = cluster_sessions::upsert(&mut tx, &record)
            .await
            .expect("insert");
        assert_eq!(inserted.id, "id-1");
        assert_eq!(inserted.row_version, 0);

        let mut changed = inserted.clone();
        changed.application_version = Some("2.0".to_owned());
        let updated = cluster_sessions::upsert(&mut tx, &changed)
            .await
            .expect("upsert again");
        assert_eq!(updated.id, "id-1");
        assert_eq!(updated.application_version.as_deref(), Some("2.0"));
        assert_eq!(updated.row_version, 1, "same key bumps the row version");
        tx.commit().await.expect("commit");
        updated
    };

    let mut conn = db.pool().acquire().await.expect("acquire");
    let found = cluster_sessions::by_key(&mut conn, "webdev-1")
        .await
        .expect("by key")
        .expect("row");
    assert_eq!(found.id, "id-1");
    assert_eq!(found.user_id.as_deref(), record.user_id.as_deref());
    assert_eq!(
        cluster_sessions::by_id(&mut conn, "id-1")
            .await
            .expect("by id")
            .expect("row")
            .id,
        "id-1"
    );
    assert_eq!(
        cluster_sessions::live(&mut conn).await.expect("live").len(),
        1
    );
    assert_eq!(
        cluster_sessions::count_for_user(&mut conn, record.user_id.as_deref().unwrap())
            .await
            .expect("count"),
        1
    );
    let now = cluster_sessions::database_now_ms(&mut conn)
        .await
        .expect("clock");
    assert!(now > 0);
    drop(conn);

    // Optimistic update: the stale writer loses, the fresh one wins.
    let mut transaction = db.begin_row_write().await.expect("begin");
    let mut newer = client.clone();
    newer.user_name = Some("Alice".to_owned());
    let won = cluster_sessions::update(&mut transaction, &newer, client.row_version)
        .await
        .expect("update")
        .expect("version matched");
    assert_eq!(won.user_name.as_deref(), Some("Alice"));
    assert_eq!(won.row_version, client.row_version + 1);
    let mut stale = newer.clone();
    stale.user_name = Some("Stale".to_owned());
    assert!(
        cluster_sessions::update(&mut transaction, &stale, client.row_version)
            .await
            .expect("stale update")
            .is_none(),
        "a stale row version updates nothing"
    );
    assert_eq!(
        cluster_sessions::touch(&mut transaction, "id-1", 60_000)
            .await
            .expect("touch"),
        1
    );
    let touched = cluster_sessions::by_id(&mut transaction, "id-1")
        .await
        .expect("by id")
        .expect("row");
    assert!(touched.expires_at_ms > 0);
    transaction.commit().await.expect("commit");

    // Expire it: invisible at once, then removed by a bounded sweep.
    let mut transaction = db.begin_row_write().await.expect("begin");
    let mut expired = cluster_sessions::by_id(&mut transaction, "id-1")
        .await
        .expect("by id")
        .expect("row");
    expired.expires_at_ms = 0;
    expired.row_version = touched.row_version;
    let stored = cluster_sessions::update(&mut transaction, &expired, touched.row_version)
        .await
        .expect("expire")
        .expect("version matched");
    assert_eq!(stored.expires_at_ms, 0);
    transaction.commit().await.expect("commit");

    let mut conn = db.pool().acquire().await.expect("acquire");
    assert!(
        cluster_sessions::by_id(&mut conn, "id-1")
            .await
            .expect("by id")
            .is_none(),
        "an expired row is invisible before the sweep"
    );
    assert_eq!(
        cluster_sessions::live(&mut conn).await.expect("live").len(),
        0
    );
    assert_eq!(
        cluster_sessions::count_all(&mut conn).await.expect("count"),
        1
    );
    drop(conn);

    let mut transaction = db.begin_row_write().await.expect("begin");
    let removed = cluster_sessions::expire_sessions(&mut transaction)
        .await
        .expect("sweep");
    assert_eq!(
        removed.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        vec!["id-1".to_owned()]
    );
    transaction.commit().await.expect("commit");

    let mut conn = db.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::count_all(&mut conn).await.expect("count"),
        0
    );
}

#[tokio::test]
async fn live_stream_pairings_release_once_and_report_emptied_streams() {
    let db = test_db().await;
    let mut transaction = db.begin_row_write().await.expect("begin");
    cluster_sessions::add_live_stream_session(&mut transaction, "live-1", "sess-1", "play-1")
        .await
        .expect("pair one");
    cluster_sessions::add_live_stream_session(&mut transaction, "live-1", "sess-2", "play-2")
        .await
        .expect("pair two");
    cluster_sessions::add_live_stream_session(&mut transaction, "live-2", "sess-1", "play-3")
        .await
        .expect("pair other stream");

    // A release under the play-session id drops the whole pairing.
    let first = cluster_sessions::release_live_stream_session(
        &mut transaction,
        "live-1",
        "play-1",
        "play-1",
    )
    .await
    .expect("release first");
    assert_eq!(
        first.removed,
        vec![("sess-1".to_owned(), "play-1".to_owned())]
    );
    assert_eq!(first.remaining, 1);

    // A duplicate release removes nothing and leaves the other viewer alone.
    let duplicate = cluster_sessions::release_live_stream_session(
        &mut transaction,
        "live-1",
        "sess-1",
        "sess-1",
    )
    .await
    .expect("duplicate");
    assert_eq!(duplicate.removed.len(), 0);
    assert_eq!(duplicate.remaining, 1);

    let viewers = cluster_sessions::live_stream_sessions(&mut transaction, "live-1")
        .await
        .expect("viewers");
    assert_eq!(
        viewers,
        vec![LiveStreamSessionRecord {
            live_stream_id: "live-1".to_owned(),
            session_id: "sess-2".to_owned(),
            play_session_id: "play-2".to_owned(),
        }]
    );

    let last = cluster_sessions::release_live_stream_session(
        &mut transaction,
        "live-1",
        "sess-2",
        "sess-2",
    )
    .await
    .expect("release last");
    assert_eq!(last.remaining, 0);

    // Ending a session drops all its pairings and names each stream it emptied.
    let emptied = cluster_sessions::release_session_from_live_streams(&mut transaction, "sess-1")
        .await
        .expect("release session");
    assert_eq!(emptied, vec!["live-2".to_owned()]);
    assert_eq!(
        cluster_sessions::live_streams_for_session(&mut transaction, "sess-1")
            .await
            .expect("streams")
            .len(),
        0
    );
    transaction.commit().await.expect("commit");
}

#[tokio::test]
async fn owner_claim_heartbeat_release_and_lapse_keep_the_row() {
    let db = test_db().await;
    let mut transaction = db.begin_row_write().await.expect("begin");
    cluster_sessions::upsert(&mut transaction, &session("id-owner", "key-owner"))
        .await
        .expect("insert");
    assert_eq!(
        cluster_sessions::claim_owner(&mut transaction, "id-owner", "pod-a", 60_000)
            .await
            .expect("claim"),
        1
    );
    assert_eq!(
        cluster_sessions::claim_owner(&mut transaction, "id-owner", "pod-a", 60_000)
            .await
            .expect("claim twice"),
        1
    );
    let claimed = cluster_sessions::by_id(&mut transaction, "id-owner")
        .await
        .expect("by id")
        .expect("row");
    assert_eq!(claimed.owner_instance_id.as_deref(), Some("pod-a"));
    assert_eq!(claimed.socket_count, 2);
    assert!(claimed.owner_expires_at_ms > 0);

    assert_eq!(
        cluster_sessions::heartbeat_owner(&mut transaction, "id-owner", "pod-b", 60_000)
            .await
            .expect("wrong owner heartbeat"),
        0
    );
    assert_eq!(
        cluster_sessions::heartbeat_owner(&mut transaction, "id-owner", "pod-a", 60_000)
            .await
            .expect("heartbeat"),
        1
    );
    assert_eq!(
        cluster_sessions::release_socket(&mut transaction, "id-owner", "pod-a", false)
            .await
            .expect("release one"),
        1
    );
    let one = cluster_sessions::by_id(&mut transaction, "id-owner")
        .await
        .expect("by id")
        .expect("row");
    assert_eq!(one.socket_count, 1);
    assert_eq!(one.owner_instance_id.as_deref(), Some("pod-a"));
    assert_eq!(
        cluster_sessions::release_socket(&mut transaction, "id-owner", "pod-a", true)
            .await
            .expect("release last"),
        1
    );
    let none = cluster_sessions::by_id(&mut transaction, "id-owner")
        .await
        .expect("by id")
        .expect("row");
    assert_eq!(none.socket_count, 0);
    assert_eq!(none.owner_instance_id, None);
    assert_eq!(none.owner_expires_at_ms, 0);

    // An owner whose heartbeat lapses is cleared, the session stays.
    cluster_sessions::claim_owner(&mut transaction, "id-owner", "pod-c", 60_000)
        .await
        .expect("claim c");
    let mut lapsed = cluster_sessions::by_id(&mut transaction, "id-owner")
        .await
        .expect("by id")
        .expect("row");
    lapsed.owner_expires_at_ms = 0;
    let version = lapsed.row_version;
    cluster_sessions::update(&mut transaction, &lapsed, version)
        .await
        .expect("lapse")
        .expect("updated");
    assert_eq!(
        cluster_sessions::expire_owners(&mut transaction)
            .await
            .expect("expire owners"),
        1
    );
    let cleared = cluster_sessions::by_id(&mut transaction, "id-owner")
        .await
        .expect("by id")
        .expect("row still lives");
    assert_eq!(cleared.owner_instance_id, None);
    assert_eq!(
        cleared.socket_count, 1,
        "lapsing an owner keeps the socket count for takeover"
    );

    cluster_sessions::lock_admission(&mut transaction, "user-1")
        .await
        .expect("admission lock");
    transaction.commit().await.expect("commit");
}

#[tokio::test]
async fn a_stale_row_version_merges_only_the_changed_fields() {
    let db = test_db().await;
    let mut transaction = db.begin_row_write().await.expect("begin");
    let base = cluster_sessions::upsert(&mut transaction, &session("id-conflict", "key-conflict"))
        .await
        .expect("insert");
    transaction.commit().await.expect("commit");

    // Writer A changes the user name.
    let mut desired_a = base.clone();
    desired_a.user_name = Some("Alice".to_owned());
    let mut transaction = db.begin_row_write().await.expect("begin");
    let after_a = cluster_sessions::update(&mut transaction, &desired_a, base.row_version)
        .await
        .expect("update A")
        .expect("A won");
    transaction.commit().await.expect("commit");

    // Writer B read the same base and changes the app version; its update
    // loses the version check, then merges its delta onto the fresh row.
    let mut desired_b = base.clone();
    desired_b.application_version = Some("2.0".to_owned());
    let mut transaction = db.begin_row_write().await.expect("begin");
    assert!(
        cluster_sessions::update(&mut transaction, &desired_b, base.row_version)
            .await
            .expect("stale update")
            .is_none(),
        "B's stale version does not update"
    );
    let current = cluster_sessions::by_id_any(&mut transaction, "id-conflict")
        .await
        .expect("re-read")
        .expect("row");
    let merged = cluster_sessions::merge_change(&base, &desired_b, &current);
    assert_eq!(merged.user_name.as_deref(), Some("Alice"), "A's field kept");
    assert_eq!(
        merged.application_version.as_deref(),
        Some("2.0"),
        "B's changed field applied"
    );
    let after_b = cluster_sessions::update(&mut transaction, &merged, current.row_version)
        .await
        .expect("update merged")
        .expect("merged update won");
    transaction.commit().await.expect("commit");
    assert_eq!(after_b.row_version, after_a.row_version + 1);
    assert_eq!(after_b.user_name.as_deref(), Some("Alice"));
    assert_eq!(after_b.application_version.as_deref(), Some("2.0"));
}

#[tokio::test]
async fn upsert_never_changes_the_primary_key_on_a_session_key_conflict() {
    let db = test_db().await;
    let mut transaction = db.begin_row_write().await.expect("begin");
    let first = cluster_sessions::upsert(&mut transaction, &session("id-first", "KEY-CASE"))
        .await
        .expect("first insert");
    let mut second = session("id-second", "KEY-CASE");
    second.application_version = Some("2.0".to_owned());
    let stored = cluster_sessions::upsert(&mut transaction, &second)
        .await
        .expect("conflict upsert");
    transaction.commit().await.expect("commit");
    assert_eq!(stored.id, first.id, "the first row's id is kept");
    assert_eq!(stored.session_key, "KEY-CASE");
    assert_eq!(stored.application_version.as_deref(), Some("2.0"));
    let mut connection = db.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_sessions::by_id_any(&mut connection, "id-second")
            .await
            .expect("read"),
        None
    );
}

#[tokio::test]
async fn merge_change_recomputed_from_the_original_delta_keeps_both_newer_conflicts() {
    let base = session("id-multi", "KEY-MULTI");
    let mut desired = base.clone();
    desired.user_name = Some("desired".to_owned());

    let mut first = base.clone();
    first.application_version = Some("2.0".to_owned());
    first.capabilities = "first".to_owned();
    let merged_once = cluster_sessions::merge_change(&base, &desired, &first);
    assert_eq!(merged_once.user_name.as_deref(), Some("desired"));
    assert_eq!(merged_once.capabilities, "first");

    let mut second = base.clone();
    second.application_version = Some("3.0".to_owned());
    second.capabilities = "second".to_owned();
    second.client = Some("newer-client".to_owned());
    let merged_twice = cluster_sessions::merge_change(&base, &desired, &second);
    assert_eq!(merged_twice.user_name.as_deref(), Some("desired"));
    assert_eq!(
        merged_twice.application_version.as_deref(),
        Some("3.0"),
        "the second writer's version is not overwritten by the first merge's copy"
    );
    assert_eq!(merged_twice.capabilities, "second");
    assert_eq!(merged_twice.client.as_deref(), Some("newer-client"));
    assert_eq!(merged_twice.row_version, second.row_version);
}
