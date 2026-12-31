//! The HA transcode ownership and schema compatibility SQL
//! (`ferrofin_db::cluster_transcodes`, `ferrofin_db::schema_compat`), on
//! `test_db()`: SQLite by default, PostgreSQL when the suite names a server.

use ferrofin_db::cluster_transcodes::{self, PublishOutcome, TranscodeJob};
use ferrofin_db::schema_compat;
use ferrofin_db::test_support::test_db;

fn job(output_id: &str) -> TranscodeJob {
    TranscodeJob {
        output_id: output_id.to_owned(),
        play_session_id: Some("session-1".to_owned()),
        device_id: Some("device-1".to_owned()),
        user_id: Some("user-1".to_owned()),
        staging_dir: format!("/transcodes/{output_id}"),
        playlist_path: format!("/transcodes/{output_id}.m3u8"),
        hash_version: 1,
        output_kind: "hls".to_owned(),
        encodes: 1,
        segment_container: "ts".to_owned(),
        segment_extension: ".ts".to_owned(),
        args_hash: Some("args-hash".to_owned()),
        ..TranscodeJob::default()
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn transcode_jobs_are_exclusive_fenced_and_resumable() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");

    let first = cluster_transcodes::acquire(&mut conn, &job("out-1"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("free row");
    assert_eq!(first.fence, 1);
    assert_eq!(first.run_start_segment, 0);
    assert_eq!(first.completed_segment, -1);
    let row = cluster_transcodes::by_id(&mut conn, "out-1")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(row.state, "starting");
    assert_eq!(row.completed_segment, -1);
    assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));

    assert!(
        cluster_transcodes::acquire(&mut conn, &job("out-1"), "pod-b", 60_000)
            .await
            .expect("acquire")
            .is_none(),
        "a live owner's job is exclusive"
    );
    assert!(
        cluster_transcodes::renew(&mut conn, "out-1", "pod-a", first.fence, 60_000)
            .await
            .expect("renew")
    );
    assert!(
        !cluster_transcodes::renew(&mut conn, "out-1", "pod-b", first.fence, 60_000)
            .await
            .expect("renew"),
        "another pod cannot renew"
    );
    assert_eq!(
        cluster_transcodes::publish_segment(&mut conn, "out-1", "pod-a", first.fence, 4, 60_000)
            .await
            .expect("publish"),
        PublishOutcome::Published
    );
    assert_eq!(
        cluster_transcodes::publish_segment(
            &mut conn,
            "out-1",
            "pod-a",
            first.fence + 1,
            5,
            60_000
        )
        .await
        .expect("stale publish"),
        PublishOutcome::LostFence,
        "a stale fence publishes nothing"
    );
    assert_eq!(
        cluster_transcodes::publish_segment(&mut conn, "out-1", "pod-a", first.fence, 3, 60_000)
            .await
            .expect("below cursor"),
        PublishOutcome::Noop,
        "same live fence below the cursor is a no-op"
    );
    assert_eq!(
        cluster_transcodes::publish_segment(&mut conn, "out-1", "pod-a", first.fence, 4, 60_000)
            .await
            .expect("same cursor"),
        PublishOutcome::Noop,
        "a concurrent duplicate publish is a no-op"
    );
    assert!(
        cluster_transcodes::handoff(&mut conn, "out-1", "pod-a", first.fence, 4, 60_000)
            .await
            .expect("handoff")
    );
    assert!(
        cluster_transcodes::release(&mut conn, "out-1", "pod-a", first.fence)
            .await
            .expect("release")
    );

    let second = cluster_transcodes::acquire(&mut conn, &job("out-1"), "pod-b", 60_000)
        .await
        .expect("acquire")
        .expect("a released handoff is acquirable");
    assert_eq!(second.fence, 2, "the fence grows on each acquire");
    assert_eq!(
        second.run_start_segment, 5,
        "a successor starts after the committed cursor"
    );
    assert_eq!(second.completed_segment, 4);
    let resumed = cluster_transcodes::by_id(&mut conn, "out-1")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(resumed.state, "starting");
    assert_eq!(
        resumed.completed_segment, 4,
        "the successor resumes at the cursor"
    );
    assert_eq!(resumed.owner_instance_id.as_deref(), Some("pod-b"));

    assert_eq!(
        cluster_transcodes::publish_segment(&mut conn, "out-1", "pod-a", first.fence, 5, 60_000)
            .await
            .expect("zombie publish"),
        PublishOutcome::LostFence,
        "the old owner cannot publish after takeover"
    );
    assert!(
        cluster_transcodes::finish(&mut conn, "out-1", "pod-b", second.fence, "finished", None)
            .await
            .expect("finish")
    );
    assert!(
        cluster_transcodes::release(&mut conn, "out-1", "pod-b", second.fence)
            .await
            .expect("release")
    );
    let done = cluster_transcodes::by_id(&mut conn, "out-1")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(done.state, "finished");
    assert_eq!(done.owner_instance_id, None);
}

#[tokio::test]
async fn a_handoff_state_cannot_be_overwritten_by_stale_heartbeats_or_finish() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");
    let token = cluster_transcodes::acquire(&mut conn, &job("out-handoff"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("row")
        .fence;
    assert_eq!(
        cluster_transcodes::publish_segment(&mut conn, "out-handoff", "pod-a", token, 2, 60_000)
            .await
            .expect("publish"),
        PublishOutcome::Published
    );
    assert!(
        cluster_transcodes::handoff(&mut conn, "out-handoff", "pod-a", token, 2, 60_000)
            .await
            .expect("handoff")
    );
    // Before the release, a concurrent heartbeat/finish must not move the
    // state back to running/finished.
    assert_eq!(
        cluster_transcodes::publish_segment(&mut conn, "out-handoff", "pod-a", token, 3, 60_000)
            .await
            .expect("stale publish"),
        PublishOutcome::LostFence,
        "publish_segment is fenced on the running state"
    );
    assert!(
        !cluster_transcodes::heartbeat(&mut conn, "out-handoff", "pod-a", token, Some(3), 60_000)
            .await
            .expect("stale heartbeat"),
        "heartbeat cannot overwrite handoff"
    );
    assert!(
        !cluster_transcodes::finish(&mut conn, "out-handoff", "pod-a", token, "finished", None)
            .await
            .expect("stale finish"),
        "finish cannot overwrite handoff"
    );
    let row = cluster_transcodes::by_id(&mut conn, "out-handoff")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(row.state, "handoff");
    assert_eq!(row.completed_segment, 2);
    assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));
}

#[tokio::test]
async fn expired_transcode_jobs_are_reaped_and_reacquirable() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");
    let token = cluster_transcodes::acquire(&mut conn, &job("out-2"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("row")
        .fence;
    assert_eq!(
        cluster_transcodes::expire_lease(&mut conn, "out-2")
            .await
            .expect("expire"),
        1
    );
    assert!(
        !cluster_transcodes::renew(&mut conn, "out-2", "pod-a", token, 60_000)
            .await
            .expect("renew"),
        "an expired lease cannot renew"
    );
    assert_eq!(
        cluster_transcodes::reap_expired(&mut conn)
            .await
            .expect("reap"),
        1
    );
    let reaped = cluster_transcodes::by_id(&mut conn, "out-2")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(reaped.state, "failed");
    assert_eq!(reaped.owner_instance_id, None);
    let second = cluster_transcodes::acquire(&mut conn, &job("out-2"), "pod-b", 60_000)
        .await
        .expect("acquire")
        .expect("a reaped row is acquirable");
    assert!(second.fence > token);
}

/// DT-03: every publish is fenced; a stale owner's commit and process update
/// affect zero rows, and the successor keeps its generation.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn dt_03_stale_owner_commit_is_rejected() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");
    let first = cluster_transcodes::acquire(&mut conn, &job("out-fence"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("free row");
    assert!(
        cluster_transcodes::set_generation(
            &mut conn,
            "out-fence",
            "pod-a",
            first.fence,
            "/share/out-fence/gen-0000000001",
            "/share/out-fence/gen-0000000001/out-fence.m3u8",
            Some("/share/out-fence/gen-0000000001/out-fence-1.ts"),
        )
        .await
        .expect("name generation")
    );
    assert_eq!(
        cluster_transcodes::publish_segment(
            &mut conn,
            "out-fence",
            "pod-a",
            first.fence,
            1,
            60_000
        )
        .await
        .expect("publish"),
        PublishOutcome::Published
    );
    // A stale owner cannot move the cursor backwards either (same live fence
    // below cursor = no-op, not a lost fence).
    assert_eq!(
        cluster_transcodes::publish_segment(
            &mut conn,
            "out-fence",
            "pod-a",
            first.fence,
            0,
            60_000
        )
        .await
        .expect("monotonic publish"),
        PublishOutcome::Noop,
        "CompletedSegment only grows"
    );
    assert_eq!(
        cluster_transcodes::expire_lease(&mut conn, "out-fence")
            .await
            .expect("expire"),
        1
    );
    let second = cluster_transcodes::acquire(&mut conn, &job("out-fence"), "pod-b", 60_000)
        .await
        .expect("acquire")
        .expect("expired row is acquirable");
    assert_eq!(second.fence, 2);
    assert_eq!(second.completed_segment, 1);
    assert_eq!(second.run_start_segment, 2);

    // The old owner wakes up after the takeover: its fenced updates all match
    // nothing.
    assert_eq!(
        cluster_transcodes::publish_segment(
            &mut conn,
            "out-fence",
            "pod-a",
            first.fence,
            2,
            60_000
        )
        .await
        .expect("stale publish"),
        PublishOutcome::LostFence
    );
    assert!(
        !cluster_transcodes::set_process_id(&mut conn, "out-fence", "pod-a", first.fence, 4242)
            .await
            .expect("stale process id")
    );
    assert!(
        !cluster_transcodes::release(&mut conn, "out-fence", "pod-a", first.fence)
            .await
            .expect("stale release")
    );
    assert!(
        cluster_transcodes::set_process_id(&mut conn, "out-fence", "pod-b", second.fence, 4243)
            .await
            .expect("current process id")
    );
    assert_eq!(
        cluster_transcodes::publish_segment(
            &mut conn,
            "out-fence",
            "pod-b",
            second.fence,
            2,
            60_000
        )
        .await
        .expect("current publish"),
        PublishOutcome::Published
    );
    let row = cluster_transcodes::by_id(&mut conn, "out-fence")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(row.fencing_token, 2);
    assert_eq!(row.completed_segment, 2);
    assert_eq!(row.process_id, Some(4243));
    assert_eq!(row.attempt, 1);
    assert_eq!(row.hash_version, 1);
    assert_eq!(row.segment_extension, ".ts");
}

#[tokio::test]
async fn schema_compatibility_level_is_seeded_and_parsed() {
    let db = test_db().await;
    let mut conn = db.pool().acquire().await.expect("acquire");
    let level = schema_compat::level(&mut conn).await.expect("level");
    drop(conn);
    assert_eq!(level, 1);
    assert!(schema_compat::is_compatible(level));
    assert_eq!(schema_compat::level_of(&db).await.expect("level of"), 1);
    assert!(!schema_compat::is_compatible(
        schema_compat::MAX_SCHEMA_COMPAT + 1
    ));
    assert!(!schema_compat::is_compatible(
        schema_compat::MIN_SCHEMA_COMPAT - 1
    ));
    assert_eq!(schema_compat::parse_level(None), 0);
    assert_eq!(schema_compat::parse_level(Some("not-a-number")), 0);
    db.meta_set(schema_compat::SCHEMA_COMPAT_KEY, "2")
        .await
        .expect("set");
    assert_eq!(schema_compat::level_of(&db).await.expect("level of"), 2);
}
