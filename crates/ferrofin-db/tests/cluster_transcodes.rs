//! The HA transcode ownership and schema compatibility SQL
//! (`ferrofin_db::cluster_transcodes`, `ferrofin_db::schema_compat`), on
//! `test_db()`: SQLite by default, PostgreSQL when the suite names a server.

use ferrofin_db::cluster_transcodes::{self, PublishOutcome, TranscodeJob};
use ferrofin_db::schema_compat;
use ferrofin_db::sql;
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

/// A handoff row is acquirable immediately even while its old owner's short
/// lease is still valid (`retry_decision` treats handoff as ResumeHandoff).
#[tokio::test]
async fn handoff_row_is_acquirable_before_release_with_valid_lease() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");
    let first = cluster_transcodes::acquire(&mut conn, &job("handoff-live"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("row");
    assert!(
        cluster_transcodes::handoff(&mut conn, "handoff-live", "pod-a", first.fence, 5, 60_000)
            .await
            .expect("handoff")
    );
    let second = cluster_transcodes::acquire(&mut conn, &job("handoff-live"), "pod-b", 60_000)
        .await
        .expect("acquire")
        .expect("handoff is not live even with a valid lease");
    assert_eq!(second.fence, first.fence + 1);
    assert_eq!(second.run_start_segment, 6);
    assert!(
        !cluster_transcodes::release(&mut conn, "handoff-live", "pod-a", first.fence)
            .await
            .expect("stale release"),
        "the old owner's release matches nothing after takeover"
    );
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

/// DT-07: every row of the design's retry state table (section 4.4).
#[test]
fn dt_07_retry_state_machine() {
    use ferrofin_db::cluster_transcodes::{RetryDecision, retry_decision};

    let row = |state: &str, process: Option<i64>, lease: i64| TranscodeJob {
        output_id: "out".to_owned(),
        owner_instance_id: Some("pod-a".to_owned()),
        state: state.to_owned(),
        process_id: process,
        lease_expires_at_ms: lease,
        ..TranscodeJob::default()
    };
    let now = 1_000;
    assert_eq!(
        retry_decision(&row("starting", None, now + 1), now),
        RetryDecision::Attach
    );
    assert_eq!(
        retry_decision(&row("starting", None, now), now),
        RetryDecision::Retry
    );
    assert_eq!(
        retry_decision(&row("running", Some(42), now + 1), now),
        RetryDecision::Attach
    );
    assert_eq!(
        retry_decision(&row("running", Some(42), now), now),
        RetryDecision::Takeover
    );
    assert_eq!(
        retry_decision(&row("starting", Some(42), now), now),
        RetryDecision::Takeover
    );
    assert_eq!(
        retry_decision(&row("handoff", None, 0), now),
        RetryDecision::ResumeHandoff
    );
    for state in ["finished", "failed"] {
        assert_eq!(
            retry_decision(&row(state, None, 0), now),
            RetryDecision::Terminal
        );
    }
    let mut released = row("starting", None, 0);
    released.owner_instance_id = None;
    assert_eq!(retry_decision(&released, now), RetryDecision::Retry);
    let mut released = row("running", Some(42), 0);
    released.owner_instance_id = None;
    assert_eq!(retry_decision(&released, now), RetryDecision::Takeover);
}

/// DT-07 at the row: a starting row with no process is retried at 0; a running
/// row with a process is only taken over with a higher fence at N+1; a handoff
/// resumes at HandoffSegment + 1. `abandon` gives a row back without moving the
/// cursor.
#[tokio::test]
async fn dt_07_retry_and_handoff_rows_advance_the_fence_and_cursor() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");
    let first = cluster_transcodes::acquire(&mut conn, &job("dt07"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("fresh");
    cluster_transcodes::expire_lease(&mut conn, "dt07")
        .await
        .expect("expire");
    let retried = cluster_transcodes::acquire(&mut conn, &job("dt07"), "pod-b", 60_000)
        .await
        .expect("acquire")
        .expect("retry");
    assert_eq!(retried.fence, first.fence + 1);
    assert_eq!(
        retried.run_start_segment, 0,
        "a retry restarts the same work"
    );
    assert!(
        cluster_transcodes::set_process_id(&mut conn, "dt07", "pod-b", retried.fence, 4321)
            .await
            .expect("started")
    );
    assert_eq!(
        cluster_transcodes::publish_segment(&mut conn, "dt07", "pod-b", retried.fence, 6, 60_000)
            .await
            .expect("publish"),
        PublishOutcome::Published
    );
    cluster_transcodes::expire_lease(&mut conn, "dt07")
        .await
        .expect("expire");
    let taken = cluster_transcodes::acquire(&mut conn, &job("dt07"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("takeover");
    assert_eq!(taken.completed_segment, 6);
    assert_eq!(taken.run_start_segment, 7);
    let row = cluster_transcodes::by_id(&mut conn, "dt07")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(
        row.process_id, None,
        "a takeover clears the dead process id"
    );

    assert!(
        cluster_transcodes::abandon(&mut conn, "dt07", "pod-a", taken.fence)
            .await
            .expect("abandon")
    );
    let row = cluster_transcodes::by_id(&mut conn, "dt07")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(row.state, "starting");
    assert_eq!(row.owner_instance_id, None);
    assert_eq!(row.completed_segment, 6, "abandon keeps the cursor");
    let next = cluster_transcodes::acquire(&mut conn, &job("dt07"), "pod-c", 60_000)
        .await
        .expect("acquire")
        .expect("free after abandon");
    assert_eq!(next.run_start_segment, 7);

    assert!(
        cluster_transcodes::handoff(&mut conn, "dt07", "pod-c", next.fence, 9, 60_000)
            .await
            .expect("handoff")
    );
    assert!(
        cluster_transcodes::release(&mut conn, "dt07", "pod-c", next.fence)
            .await
            .expect("release")
    );
    let resumed = cluster_transcodes::acquire(&mut conn, &job("dt07"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("handoff resumes at once");
    assert_eq!(resumed.completed_segment, 9);
    assert_eq!(resumed.run_start_segment, 10);
}

/// DT-08 activity: per-pod active refcounts sum across pods, touches refresh
/// the stamp, and removing/clearing/pruning work.
#[tokio::test]
async fn transcode_activity_aggregates_across_pods_and_prunes() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");
    cluster_transcodes::record_activity(&mut conn, "out-a", "pod-a", 2)
        .await
        .expect("record a");
    cluster_transcodes::record_activity(&mut conn, "out-a", "pod-b", 1)
        .await
        .expect("record b");
    cluster_transcodes::touch_activity(&mut conn, "out-a", "pod-b")
        .await
        .expect("touch b");
    let activity = cluster_transcodes::cluster_activity(&mut conn, "out-a")
        .await
        .expect("activity");
    assert_eq!(activity.active_requests, 3);
    assert!(activity.last_activity_at_ms.is_some());
    cluster_transcodes::remove_activity(&mut conn, "out-a", "pod-a")
        .await
        .expect("remove a");
    let activity = cluster_transcodes::cluster_activity(&mut conn, "out-a")
        .await
        .expect("activity");
    assert_eq!(activity.active_requests, 1);
    assert_eq!(
        cluster_transcodes::prune_activity(&mut conn, -1)
            .await
            .expect("prune future"),
        1,
        "an activity stamp older than now + 1 is pruned"
    );
    cluster_transcodes::record_activity(&mut conn, "out-a", "pod-b", 0)
        .await
        .expect("record b");
    assert_eq!(
        cluster_transcodes::clear_activity(&mut conn, "out-a")
            .await
            .expect("clear"),
        1
    );
    let empty = cluster_transcodes::cluster_activity(&mut conn, "out-a")
        .await
        .expect("empty");
    assert_eq!(empty.active_requests, 0);
    assert_eq!(empty.last_activity_at_ms, None);

    // An active consumer keeps a fresh stamp even when the caller passes an
    // old age; a newer stamp is never moved backwards by a stale sync.
    cluster_transcodes::record_activity_aged(&mut conn, "out-a", "pod-c", 1, 60_000)
        .await
        .expect("fresh active");
    let fresh = cluster_transcodes::cluster_activity_within(&mut conn, "out-a", 60_000)
        .await
        .expect("fresh");
    assert_eq!(fresh.active_requests, 1);
    let fresh_stamp = fresh.last_activity_at_ms.expect("stamp");
    cluster_transcodes::record_activity_aged(&mut conn, "out-a", "pod-c", 0, 60_000)
        .await
        .expect("stale zero");
    let regressed = cluster_transcodes::cluster_activity(&mut conn, "out-a")
        .await
        .expect("regressed");
    assert_eq!(
        regressed.last_activity_at_ms,
        Some(fresh_stamp),
        "a stale sync cannot move the stamp backwards"
    );
    // A dead pod's old ActiveRequests > 0 ages out of the windowed count.
    sql::query(
        r#"UPDATE "FerrofinTranscodeActivity" SET "ActiveRequests" = 1,
              "LastActivityAtMs" = 0 WHERE "OutputId" = 'out-a'"#,
    )
    .execute(&mut conn)
    .await
    .expect("age activity");
    let stale = cluster_transcodes::cluster_activity_within(&mut conn, "out-a", 60_000)
        .await
        .expect("stale");
    assert_eq!(stale.active_requests, 0, "stale active count ignored");
}

/// DT-11: queue_depth counts rows assigned to a pod, still starting with no
/// process id and an unexpired lease; running, expired and terminal rows are
/// excluded.
#[tokio::test]
async fn queue_depth_counts_only_unexpired_starting_rows_with_an_owner() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");
    assert_eq!(
        cluster_transcodes::queue_depth(&mut conn)
            .await
            .expect("empty"),
        0
    );
    cluster_transcodes::acquire(&mut conn, &job("queued-a"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("fresh");
    assert_eq!(
        cluster_transcodes::queue_depth(&mut conn)
            .await
            .expect("one queued"),
        1
    );

    // Another owner's waiting row counts too.
    cluster_transcodes::acquire(&mut conn, &job("queued-b"), "pod-b", 60_000)
        .await
        .expect("acquire")
        .expect("fresh");
    assert_eq!(
        cluster_transcodes::queue_depth(&mut conn)
            .await
            .expect("two queued"),
        2
    );

    // A started row (process id set, state running) is not queued.
    let started = cluster_transcodes::acquire(&mut conn, &job("running-c"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("fresh");
    assert!(
        cluster_transcodes::set_process_id(&mut conn, "running-c", "pod-a", started.fence, 42)
            .await
            .expect("pid")
    );
    assert_eq!(
        cluster_transcodes::queue_depth(&mut conn)
            .await
            .expect("running excluded"),
        2
    );

    // An expired starting row is not queued.
    cluster_transcodes::acquire(&mut conn, &job("expired-d"), "pod-a", 60_000)
        .await
        .expect("acquire")
        .expect("fresh");
    sql::query(
        r#"UPDATE "FerrofinTranscodeJobs" SET "LeaseExpiresAtMs" = 0
           WHERE "OutputId" = 'expired-d'"#,
    )
    .execute(&mut conn)
    .await
    .expect("expire");
    assert_eq!(
        cluster_transcodes::queue_depth(&mut conn)
            .await
            .expect("expired excluded"),
        2
    );

    // A finished row is not queued even while its lease would still be valid.
    let queued_a = cluster_transcodes::by_id(&mut conn, "queued-a")
        .await
        .expect("read")
        .expect("row");
    assert!(
        cluster_transcodes::finish(
            &mut conn,
            "queued-a",
            "pod-a",
            queued_a.fencing_token,
            "finished",
            None
        )
        .await
        .expect("finish")
    );
    assert_eq!(
        cluster_transcodes::queue_depth(&mut conn)
            .await
            .expect("terminal excluded"),
        1
    );
}
