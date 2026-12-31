//! The HA SyncPlay tables' SQL (`ferrofin_db::cluster_syncplay`), on the test
//! database (`test_db()` is SQLite by default, and PostgreSQL when the suite
//! names a server).

use ferrofin_db::cluster_sessions::{self, SessionRecord};
use ferrofin_db::cluster_syncplay::{self, GroupRecord, MemberRecord};
use ferrofin_db::test_support::test_db;

fn group(id: &str) -> GroupRecord {
    GroupRecord {
        id: id.to_owned(),
        name: Some("movie night".to_owned()),
        state: "{}".to_owned(),
        play_queue: "{}".to_owned(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
        row_version: 0,
    }
}

fn member(group_id: &str, session_id: &str) -> MemberRecord {
    MemberRecord {
        group_id: group_id.to_owned(),
        session_id: session_id.to_owned(),
        user_id: Some("01234567-89AB-CDEF-0123-456789ABCDEF".to_owned()),
        user_name: Some("Alice".to_owned()),
        joined_at_ms: 2_000,
    }
}

fn session(id: &str, expires_at_ms: i64) -> SessionRecord {
    SessionRecord {
        id: id.to_owned(),
        session_key: id.to_owned(),
        user_id: None,
        user_name: None,
        client: Some("Web".to_owned()),
        device_id: id.to_owned(),
        device_name: None,
        application_version: None,
        remote_end_point: None,
        server_id: None,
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
        expires_at_ms,
        row_version: 0,
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one linear scenario over the sync-play SQL
async fn syncplay_groups_bump_versions_prune_dead_sessions_and_cascade() {
    let db = test_db().await;

    // Seed live and expired sessions: pruning follows session expiry.
    let mut tx = db.begin_row_write().await.expect("begin");
    cluster_sessions::upsert(&mut tx, &session("s1", 9_999_999_999_999))
        .await
        .expect("live session");
    cluster_sessions::upsert(&mut tx, &session("s2", 0))
        .await
        .expect("expired session");
    cluster_syncplay::save_all(
        &mut tx,
        &[
            (group("g1"), vec![member("g1", "s1"), member("g1", "s2")]),
            (group("g2"), vec![member("g2", "s3")]),
        ],
    )
    .await
    .expect("save groups");
    tx.commit().await.expect("commit");

    let mut conn = db.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_syncplay::group_count(&mut conn)
            .await
            .expect("count"),
        2
    );
    let groups = cluster_syncplay::groups(&mut conn).await.expect("groups");
    assert_eq!(groups.len(), 2);
    assert!(groups.iter().all(|row| row.row_version == 0));
    assert_eq!(
        cluster_syncplay::members(&mut conn)
            .await
            .expect("members")
            .len(),
        3
    );
    drop(conn);

    // Saving an unchanged registry writes nothing and does not bump versions.
    let before = {
        let mut conn = db.pool().acquire().await.expect("acquire");
        cluster_syncplay::groups(&mut conn).await.expect("groups")
    };
    let mut tx = db.begin_row_write().await.expect("begin");
    cluster_syncplay::save_all(
        &mut tx,
        &[
            (group("g1"), vec![member("g1", "s1"), member("g1", "s2")]),
            (group("g2"), vec![member("g2", "s3")]),
        ],
    )
    .await
    .expect("save unchanged");
    tx.commit().await.expect("commit");
    {
        let mut conn = db.pool().acquire().await.expect("acquire");
        let after = cluster_syncplay::groups(&mut conn).await.expect("groups");
        assert_eq!(after, before, "an unchanged save did not rewrite rows");
    }

    // Changing g1 bumps only its version; removing g2 cascades its members.
    let mut changed = group("g1");
    changed.state = r#"{"changed":true}"#.to_owned();
    let mut tx = db.begin_row_write().await.expect("begin");
    cluster_syncplay::save_all(
        &mut tx,
        &[(changed, vec![member("g1", "s1"), member("g1", "s2")])],
    )
    .await
    .expect("save changed");
    tx.commit().await.expect("commit");

    {
        let mut conn = db.pool().acquire().await.expect("acquire");
        let groups = cluster_syncplay::groups(&mut conn).await.expect("groups");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "g1");
        assert_eq!(groups[0].state, r#"{"changed":true}"#);
        assert_eq!(groups[0].row_version, 1);
        assert_eq!(
            cluster_syncplay::members(&mut conn)
                .await
                .expect("members")
                .len(),
            2,
            "the removed group's members cascaded"
        );
    }

    // A dead pod's expired session row prunes its membership; a group left
    // empty is removed.
    let mut tx = db.begin_row_write().await.expect("begin");
    assert_eq!(
        cluster_syncplay::prune_expired_members(&mut tx)
            .await
            .expect("prune"),
        1
    );
    tx.commit().await.expect("commit");
    {
        let mut conn = db.pool().acquire().await.expect("acquire");
        let members = cluster_syncplay::members(&mut conn).await.expect("members");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].session_id, "s1");
    }

    let mut tx = db.begin_row_write().await.expect("begin");
    cluster_syncplay::delete_group(&mut tx, "g1")
        .await
        .expect("delete group");
    tx.commit().await.expect("commit");
    let mut tx = db.begin_row_write().await.expect("begin");
    assert_eq!(
        cluster_syncplay::delete_empty_groups(&mut tx)
            .await
            .expect("delete empty"),
        0
    );
    tx.commit().await.expect("commit");
    {
        let mut conn = db.pool().acquire().await.expect("acquire");
        assert_eq!(
            cluster_syncplay::members(&mut conn)
                .await
                .expect("members")
                .len(),
            0
        );
    }

    // One session, one group: the unique index refuses a second membership.
    let mut tx = db.begin_row_write().await.expect("begin");
    cluster_syncplay::save_all(
        &mut tx,
        &[
            (group("g1"), vec![member("g1", "s1")]),
            (group("g2"), vec![member("g2", "s1")]),
        ],
    )
    .await
    .expect_err("duplicate session membership is refused");
    tx.rollback().await.expect("rollback");
}
