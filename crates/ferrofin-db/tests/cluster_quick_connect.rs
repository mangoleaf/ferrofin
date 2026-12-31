//! The HA Quick Connect table's SQL (`ferrofin_db::cluster_quick_connect`), on
//! the test database (`test_db()` is SQLite by default, and PostgreSQL when the
//! suite names a server).

use ferrofin_db::cluster_quick_connect::{self, RequestRecord};
use ferrofin_db::test_support::test_db;

fn request(code: &str, secret: &str, remote_ip: Option<&str>) -> RequestRecord {
    RequestRecord {
        code: code.to_owned(),
        secret: secret.to_owned(),
        device_id: Some("dev-1".to_owned()),
        device_name: Some("Phone".to_owned()),
        client: Some("Web".to_owned()),
        application_version: Some("1.0".to_owned()),
        remote_ip: remote_ip.map(ToOwned::to_owned),
        ..RequestRecord::default()
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one linear scenario over the quick connect SQL
async fn quick_connect_rows_expire_claim_and_enforce_one_time_use() {
    let db = test_db().await;
    let ttl = 10 * 60 * 1000;

    let mut tx = db.begin_row_write().await.expect("begin");
    cluster_quick_connect::insert(
        &mut tx,
        &request("111111", "secret-a", Some("10.0.0.1")),
        ttl,
    )
    .await
    .expect("insert a");
    cluster_quick_connect::insert(
        &mut tx,
        &request("222222", "secret-b", Some("10.0.0.1")),
        ttl,
    )
    .await
    .expect("insert b");
    cluster_quick_connect::insert(&mut tx, &request("333333", "secret-c", None), ttl)
        .await
        .expect("insert c");
    tx.commit().await.expect("commit");

    let mut conn = db.pool().acquire().await.expect("acquire");
    assert_eq!(
        cluster_quick_connect::codes(&mut conn)
            .await
            .expect("codes")
            .len(),
        3
    );
    assert_eq!(
        cluster_quick_connect::pending_for_ip(&mut conn, Some("10.0.0.1"))
            .await
            .expect("pending ip"),
        2
    );
    assert_eq!(
        cluster_quick_connect::pending_for_ip(&mut conn, None)
            .await
            .expect("pending no ip"),
        1
    );
    assert_eq!(
        cluster_quick_connect::pending_total(&mut conn)
            .await
            .expect("pending total"),
        3
    );
    let row = cluster_quick_connect::by_code(&mut conn, "111111")
        .await
        .expect("by code")
        .expect("row");
    assert_eq!(row.secret, "secret-a");
    assert_eq!(row.authenticated, 0);
    assert_eq!(row.claimed_at_ms, None);
    assert!(row.expires_at_ms > row.created_at_ms);
    drop(conn);

    // Drop one IP's oldest pending request only.
    let mut tx = db.begin_row_write().await.expect("begin");
    assert_eq!(
        cluster_quick_connect::drop_oldest_for_ip(&mut tx, Some("10.0.0.1"), 1)
            .await
            .expect("drop oldest ip"),
        1
    );
    tx.commit().await.expect("commit");
    let mut conn = db.pool().acquire().await.expect("acquire");
    assert!(
        cluster_quick_connect::by_code(&mut conn, "111111")
            .await
            .expect("by code")
            .is_none()
    );
    assert!(
        cluster_quick_connect::by_code(&mut conn, "222222")
            .await
            .expect("by code")
            .is_some()
    );
    drop(conn);

    // Authorization is guarded, records the user in the same statement, and
    // a second authorization changes nothing.
    let mut tx = db.begin_row_write().await.expect("begin");
    let claimed =
        cluster_quick_connect::authorize(&mut tx, "222222", "01234567-89AB-CDEF-0123-456789ABCDEF")
            .await
            .expect("authorize")
            .expect("pending row");
    assert_eq!(claimed.authenticated, 1);
    assert_eq!(
        claimed.user_id.as_deref(),
        Some("01234567-89AB-CDEF-0123-456789ABCDEF")
    );
    assert!(
        cluster_quick_connect::authorize(
            &mut tx,
            "222222",
            "01234567-89AB-CDEF-0123-456789ABCDEF",
        )
        .await
        .expect("authorize again")
        .is_none()
    );
    tx.commit().await.expect("commit");

    let mut conn = db.pool().acquire().await.expect("acquire");
    let authorized = cluster_quick_connect::by_secret(&mut conn, "secret-b")
        .await
        .expect("by secret")
        .expect("row");
    assert_eq!(
        authorized.user_id.as_deref(),
        Some("01234567-89AB-CDEF-0123-456789ABCDEF")
    );
    drop(conn);

    let mut tx = db.begin_row_write().await.expect("begin");
    let one = cluster_quick_connect::claim(&mut tx, "secret-b")
        .await
        .expect("first claim")
        .expect("claimed once");
    assert_eq!(
        one.user_id.as_deref(),
        Some("01234567-89AB-CDEF-0123-456789ABCDEF")
    );
    let claimed_at_ms = one.claimed_at_ms.expect("claim time");
    assert!(
        cluster_quick_connect::claim(&mut tx, "secret-b")
            .await
            .expect("second claim")
            .is_none(),
        "the second caller gets no row"
    );
    assert_eq!(
        cluster_quick_connect::release_claim(&mut tx, "secret-b", claimed_at_ms)
            .await
            .expect("release"),
        1
    );
    let retried = cluster_quick_connect::claim(&mut tx, "secret-b")
        .await
        .expect("retry claim")
        .expect("released claim is claimable again");
    assert!(retried.claimed_at_ms.is_some());
    tx.commit().await.expect("commit");

    // A failed authorization leaves the pending request unchanged.
    let mut tx = db.begin_row_write().await.expect("begin");
    assert!(
        cluster_quick_connect::authorize(&mut tx, "999999", "user")
            .await
            .expect("missing code")
            .is_none()
    );
    tx.rollback().await.expect("rollback");

    // Expiry is sweep-based and uses the database clock.
    let mut tx = db.begin_row_write().await.expect("begin");
    cluster_quick_connect::insert(&mut tx, &request("444444", "secret-d", None), -1_000)
        .await
        .expect("expired insert");
    tx.commit().await.expect("commit");
    let mut tx = db.begin_row_write().await.expect("begin");
    assert_eq!(
        cluster_quick_connect::expire(&mut tx)
            .await
            .expect("expire"),
        1
    );
    tx.commit().await.expect("commit");

    // Total cap drops the oldest pending request from any address.
    let mut tx = db.begin_row_write().await.expect("begin");
    cluster_quick_connect::insert(
        &mut tx,
        &request("555555", "secret-e", Some("10.0.0.2")),
        ttl,
    )
    .await
    .expect("insert e");
    cluster_quick_connect::insert(
        &mut tx,
        &request("666666", "secret-f", Some("10.0.0.3")),
        ttl,
    )
    .await
    .expect("insert f");
    assert_eq!(
        cluster_quick_connect::drop_oldest(&mut tx, 1)
            .await
            .expect("drop oldest total"),
        1
    );
    tx.commit().await.expect("commit");
    let mut conn = db.pool().acquire().await.expect("acquire");
    // 222222 is authorized and 333333 is still pending; the oldest pending is
    // 333333, so it is the one dropped.
    assert!(
        cluster_quick_connect::by_code(&mut conn, "333333")
            .await
            .expect("by code")
            .is_none()
    );
    assert!(
        cluster_quick_connect::by_code(&mut conn, "222222")
            .await
            .expect("by code")
            .is_some(),
        "authorized requests are kept"
    );
}
