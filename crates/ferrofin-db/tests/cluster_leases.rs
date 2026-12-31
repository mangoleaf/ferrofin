//! The HA lease, scan-queue and Live TV ownership SQL
//! (`ferrofin_db::cluster_leases`, `cluster_scan_requests`, `cluster_livetv`),
//! on `test_db()`: SQLite by default, PostgreSQL when the suite names a server.

use ferrofin_db::cluster_leases;
use ferrofin_db::cluster_livetv;
use ferrofin_db::cluster_scan_requests::{self, ScanRequestRecord};
use ferrofin_db::sql;
use ferrofin_db::test_support::test_db;

#[tokio::test]
async fn leases_are_exclusive_renewable_releasable_and_fenced() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");

    let first = cluster_leases::acquire(&mut conn, "task:x", "pod-a", 60_000, None)
        .await
        .expect("acquire")
        .expect("free lease");
    assert_eq!(first, 1);
    assert!(
        cluster_leases::acquire(&mut conn, "task:x", "pod-b", 60_000, None)
            .await
            .expect("acquire")
            .is_none(),
        "a live lease is exclusive"
    );
    assert!(
        cluster_leases::renew(&mut conn, "task:x", "pod-a", first, 60_000)
            .await
            .expect("renew")
    );
    assert!(
        !cluster_leases::renew(&mut conn, "task:x", "pod-b", first, 60_000)
            .await
            .expect("renew"),
        "another owner cannot renew"
    );
    assert!(
        cluster_leases::still_owned(&mut conn, "task:x", "pod-a", first)
            .await
            .expect("check")
    );
    assert!(
        cluster_leases::release(&mut conn, "task:x", "pod-a", first)
            .await
            .expect("release")
    );
    let second = cluster_leases::acquire(&mut conn, "task:x", "pod-b", 60_000, None)
        .await
        .expect("acquire")
        .expect("released lease is free");
    assert_eq!(second, 2, "the fence grows on each acquire");
    assert!(
        !cluster_leases::still_owned(&mut conn, "task:x", "pod-a", first)
            .await
            .expect("check"),
        "the old fence is refused"
    );

    sql::query(r#"UPDATE "FerrofinLeases" SET "ExpiresAtMs" = 0 WHERE "Name" = 'task:x'"#)
        .execute(&mut conn)
        .await
        .expect("expire");
    assert!(
        !cluster_leases::renew(&mut conn, "task:x", "pod-b", second, 60_000)
            .await
            .expect("renew"),
        "an expired lease cannot renew"
    );
    let third = cluster_leases::acquire(&mut conn, "task:x", "pod-c", 60_000, Some(r#"{"k":1}"#))
        .await
        .expect("acquire")
        .expect("an expired lease is acquirable");
    assert_eq!(third, 3);
    let row = cluster_leases::read(&mut conn, "task:x")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(row.owner_instance_id.as_deref(), Some("pod-c"));
    assert_eq!(row.metadata.as_deref(), Some(r#"{"k":1}"#));

    let missing = cluster_leases::read(&mut conn, "no-such")
        .await
        .expect("read");
    assert!(missing.is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one linear scenario over the scan queue SQL
async fn scan_requests_coalesce_claim_reclaim_and_finish() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");

    let request = |key: &str, priority: i64| ScanRequestRecord {
        request_key: key.to_owned(),
        target_kind: "library".to_owned(),
        target_id: Some(key.to_owned()),
        priority,
        requested_by: Some("test".to_owned()),
        ..ScanRequestRecord::default()
    };
    let first = cluster_scan_requests::enqueue(&mut conn, &request("library:a", 1))
        .await
        .expect("enqueue")
        .expect("new row");
    assert!(
        cluster_scan_requests::enqueue(&mut conn, &request("library:a", 0))
            .await
            .expect("enqueue")
            .is_none(),
        "an active request coalesces"
    );
    let priority = cluster_scan_requests::enqueue(&mut conn, &request("library:b", 0))
        .await
        .expect("enqueue")
        .expect("new row");
    assert_eq!(
        cluster_scan_requests::active_count(&mut conn)
            .await
            .expect("count"),
        2
    );
    let active = cluster_scan_requests::active(&mut conn, "library:a")
        .await
        .expect("active")
        .expect("row");
    assert_eq!(active.id, first);
    assert_eq!(active.status, "pending");

    // The priority lane (0) is claimed first.
    let claimed = cluster_scan_requests::claim(&mut conn, "pod-a", 60_000)
        .await
        .expect("claim")
        .expect("pending row");
    assert_eq!(claimed.id, priority);
    assert_eq!(claimed.status, "running");
    assert_eq!(claimed.attempt, 1);
    assert_eq!(claimed.fencing_token, 1);
    assert_eq!(claimed.claimed_by.as_deref(), Some("pod-a"));
    assert!(
        !cluster_scan_requests::heartbeat(
            &mut conn,
            claimed.id,
            "pod-b",
            claimed.fencing_token,
            60_000
        )
        .await
        .expect("heartbeat"),
        "another pod cannot heartbeat the claim"
    );
    assert!(
        cluster_scan_requests::heartbeat(
            &mut conn,
            claimed.id,
            "pod-a",
            claimed.fencing_token,
            60_000
        )
        .await
        .expect("heartbeat")
    );

    // A crash expires the running row; reset returns it to pending and the
    // re-claim preserves both the attempt and fence history.
    sql::query(r#"UPDATE "FerrofinScanRequests" SET "ExpiresAtMs" = 0 WHERE "Id" = ?1"#)
        .bind(claimed.id)
        .execute(&mut conn)
        .await
        .expect("expire");
    assert_eq!(
        cluster_scan_requests::reset_expired(&mut conn)
            .await
            .expect("reset"),
        1
    );
    let reset = cluster_scan_requests::by_id(&mut conn, claimed.id)
        .await
        .expect("by id")
        .expect("row");
    assert_eq!(reset.status, "pending");
    assert_eq!(reset.attempt, 1);
    assert_eq!(reset.fencing_token, 1);

    let reclaimed = cluster_scan_requests::claim_by_id(&mut conn, claimed.id, "pod-b", 60_000)
        .await
        .expect("claim")
        .expect("row");
    assert_eq!(reclaimed.attempt, 2);
    assert_eq!(reclaimed.fencing_token, 2);
    assert_eq!(reclaimed.claimed_by.as_deref(), Some("pod-b"));
    assert!(
        !cluster_scan_requests::finish(
            &mut conn,
            claimed.id,
            "pod-a",
            claimed.fencing_token,
            "completed",
            None
        )
        .await
        .expect("finish"),
        "the zombie's outcome is discarded"
    );
    assert!(
        cluster_scan_requests::finish(
            &mut conn,
            claimed.id,
            "pod-b",
            reclaimed.fencing_token,
            "completed",
            Some(r#"{"items":0}"#)
        )
        .await
        .expect("finish")
    );
    let done = cluster_scan_requests::by_id(&mut conn, claimed.id)
        .await
        .expect("by id")
        .expect("row");
    assert_eq!(done.status, "completed");
    assert_eq!(done.result.as_deref(), Some(r#"{"items":0}"#));
    assert!(done.finished_at_ms.is_some());

    // The active unique key is free again; cancel removes an active request.
    let again = cluster_scan_requests::enqueue(&mut conn, &request("library:b", 1))
        .await
        .expect("enqueue")
        .expect("new row after completion");
    assert_ne!(again, priority);
    assert_eq!(
        cluster_scan_requests::cancel(&mut conn, "library:b")
            .await
            .expect("cancel"),
        1
    );
    let cancelled = cluster_scan_requests::active(&mut conn, "library:b")
        .await
        .expect("active");
    assert!(cancelled.is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // exclusivity, conflicts, takeover
async fn recording_and_tuner_ownership_are_exclusive_and_fail_over() {
    let db = test_db().await;
    let mut conn = db.writer().acquire().await.expect("acquire");

    let first = cluster_livetv::claim_recording(
        &mut conn,
        "recording-1",
        "pod-a",
        Some("channel-1"),
        "starting",
        60_000,
    )
    .await
    .expect("claim")
    .expect("pod A wins");
    assert_eq!(first, 1);
    assert!(
        cluster_livetv::claim_recording(
            &mut conn,
            "recording-1",
            "pod-b",
            Some("channel-1"),
            "starting",
            60_000,
        )
        .await
        .expect("claim")
        .is_none(),
        "one owner per recording"
    );
    assert!(
        cluster_livetv::heartbeat_recording(
            &mut conn,
            "recording-1",
            "pod-a",
            first,
            "recording",
            60_000,
        )
        .await
        .expect("heartbeat")
    );

    let tuner = cluster_livetv::claim_tuner(&mut conn, "tuner-1", "recording-1", "pod-a", 60_000)
        .await
        .expect("claim")
        .expect("pod A takes the tuner");
    assert!(
        cluster_livetv::claim_tuner(&mut conn, "tuner-1", "recording-2", "pod-b", 60_000)
            .await
            .expect("claim")
            .is_none(),
        "the tuner is busy"
    );
    assert!(
        cluster_livetv::claim_tuner(&mut conn, "tuner-2", "recording-1", "pod-a", 60_000)
            .await
            .expect("claim")
            .is_none(),
        "one recording holds one tuner"
    );
    assert!(
        cluster_livetv::heartbeat_tuner(
            &mut conn,
            "tuner-1",
            "recording-1",
            "pod-a",
            tuner,
            60_000
        )
        .await
        .expect("heartbeat")
    );

    sql::query(r#"UPDATE "FerrofinRecordingOwners" SET "ExpiresAtMs" = 0"#)
        .execute(&mut conn)
        .await
        .expect("expire owners");
    sql::query(r#"UPDATE "FerrofinTunerLeases" SET "ExpiresAtMs" = 0"#)
        .execute(&mut conn)
        .await
        .expect("expire tuners");
    let second = cluster_livetv::claim_recording(
        &mut conn,
        "recording-1",
        "pod-b",
        Some("channel-1"),
        "starting",
        60_000,
    )
    .await
    .expect("claim")
    .expect("pod B takes over");
    assert_eq!(second, 2, "the takeover bumps the fence");
    assert!(
        !cluster_livetv::heartbeat_recording(
            &mut conn,
            "recording-1",
            "pod-a",
            first,
            "recording",
            60_000,
        )
        .await
        .expect("heartbeat"),
        "the zombie heartbeat is refused"
    );
    let second_tuner =
        cluster_livetv::claim_tuner(&mut conn, "tuner-1", "recording-1", "pod-b", 60_000)
            .await
            .expect("claim")
            .expect("pod B takes the tuner");
    assert_eq!(second_tuner, 2);
    assert!(
        !cluster_livetv::heartbeat_tuner(
            &mut conn,
            "tuner-1",
            "recording-1",
            "pod-a",
            tuner,
            60_000
        )
        .await
        .expect("heartbeat"),
        "the zombie tuner heartbeat is refused"
    );
    let owner = cluster_livetv::recording_owner(&mut conn, "recording-1")
        .await
        .expect("owner")
        .expect("row");
    assert_eq!(owner.owner_instance_id, "pod-b");
    assert_eq!(owner.fencing_token, 2);

    assert!(
        cluster_livetv::release_tuner(&mut conn, "tuner-1", "pod-b", second_tuner)
            .await
            .expect("release")
    );
    assert!(
        cluster_livetv::release_recording(&mut conn, "recording-1", "pod-b", second)
            .await
            .expect("release")
    );
    assert!(
        cluster_livetv::recording_owner(&mut conn, "recording-1")
            .await
            .expect("owner")
            .is_none()
    );
    assert!(
        cluster_livetv::tuner_lease(&mut conn, "tuner-1")
            .await
            .expect("tuner")
            .is_none()
    );

    // An expired tuner row under a different tuner key for the same recording
    // does not block a new attempt after takeover.
    let expired_tuner =
        cluster_livetv::claim_tuner(&mut conn, "tuner-old", "recording-4", "pod-a", 60_000)
            .await
            .expect("claim")
            .expect("old tuning");
    assert!(
        cluster_livetv::claim_tuner(&mut conn, "tuner-new", "recording-4", "pod-b", 60_000,)
            .await
            .expect("claim")
            .is_none(),
        "a live tuner row of the same recording still refuses a second tuner"
    );
    sql::query(
        r#"UPDATE "FerrofinTunerLeases" SET "ExpiresAtMs" = 0 WHERE "TunerKey" = 'tuner-old'"#,
    )
    .execute(&mut conn)
    .await
    .expect("expire old tuner");
    let new_tuner =
        cluster_livetv::claim_tuner(&mut conn, "tuner-new", "recording-4", "pod-b", 60_000)
            .await
            .expect("claim")
            .expect("the expired old tuner row is cleared on takeover");
    assert_eq!(new_tuner, 1);
    assert_eq!(expired_tuner, 1);

    // Expired rows are swept and freed.
    let _ = cluster_livetv::claim_recording(&mut conn, "recording-3", "pod-a", None, "starting", 0)
        .await
        .expect("claim");
    assert_eq!(cluster_livetv::expire(&mut conn).await.expect("expire"), 1);
    assert!(
        cluster_livetv::recording_owner(&mut conn, "recording-3")
            .await
            .expect("owner")
            .is_none()
    );
}
