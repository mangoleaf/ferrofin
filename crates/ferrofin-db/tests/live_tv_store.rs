//! The Live TV configuration store on the [`Database`] handle: tuner hosts and
//! listing providers, the two `Ferrofin*` tables behind Jellyfin's
//! `LiveTvOptions.TunerHosts` / `ListingProviders`.
//!
//! The tuner count is the Live TV availability gate (C#
//! `LiveTvManager.IsLiveTvEnabled` is `TunerHosts.Length > 0`), so it must
//! track the rows exactly — a stale count either hides Live TV from every
//! client or shows an empty view.

use ferrofin_db::{Database, sql};

/// A migrated in-memory database.
async fn db() -> Database {
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrate");
    db
}

#[tokio::test]
async fn tuner_hosts_upsert_by_id_and_drive_the_count() {
    let db = db().await;
    assert_eq!(db.live_tv_tuner_count().await.expect("count"), 0);
    let live_tv_tuner_hosts = db.live_tv_tuner_hosts().await.expect("hosts");
    assert!(live_tv_tuner_hosts.is_empty(), "{live_tv_tuner_hosts:?}");

    db.upsert_live_tv_tuner_host("B", "http://b/playlist.m3u", "m3u", "{}")
        .await
        .expect("insert b");
    db.upsert_live_tv_tuner_host("A", "http://a/old.m3u", "m3u", "{}")
        .await
        .expect("insert a");
    assert_eq!(db.live_tv_tuner_count().await.expect("count"), 2);

    // Same id: the row is replaced, not duplicated.
    db.upsert_live_tv_tuner_host("A", "http://a/new.m3u", "hdhomerun", r#"{"x":1}"#)
        .await
        .expect("update a");
    assert_eq!(db.live_tv_tuner_count().await.expect("count"), 2);
    assert_eq!(
        db.live_tv_tuner_hosts().await.expect("hosts"),
        vec![
            (
                "A".to_owned(),
                "http://a/new.m3u".to_owned(),
                "hdhomerun".to_owned(),
                r#"{"x":1}"#.to_owned(),
            ),
            (
                "B".to_owned(),
                "http://b/playlist.m3u".to_owned(),
                "m3u".to_owned(),
                "{}".to_owned(),
            ),
        ],
        "id-ordered, with the upsert's new values"
    );

    db.delete_all_live_tv_tuner_hosts().await.expect("clear");
    assert_eq!(db.live_tv_tuner_count().await.expect("count"), 0);
    let live_tv_tuner_hosts = db.live_tv_tuner_hosts().await.expect("hosts");
    assert!(live_tv_tuner_hosts.is_empty(), "{live_tv_tuner_hosts:?}");
}

/// Whether any tuner is configured is served from memory once the row cache is on, as upstream
/// answers it from its in-memory `LiveTvOptions` (gl-1154): every write through the handle drops
/// the answer, and an edit made outside it waits for an invalidation (or the TTL).
#[tokio::test]
async fn the_cached_tuner_presence_follows_every_write() {
    let db = db().await;
    db.enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
    assert!(!db.live_tv_tuner_hosts_exist().await.expect("none"));

    db.upsert_live_tv_tuner_host("A", "http://a/playlist.m3u", "m3u", "{}")
        .await
        .expect("insert a");
    assert!(
        db.live_tv_tuner_hosts_exist().await.expect("one"),
        "an upsert drops the cached answer"
    );

    db.delete_all_live_tv_tuner_hosts().await.expect("clear");
    assert!(
        !db.live_tv_tuner_hosts_exist().await.expect("none again"),
        "a delete drops the cached answer"
    );

    sql::query(
        r#"INSERT INTO "FerrofinLiveTvTunerHosts" ("Id","Url","Type","Data")
           VALUES ('B', 'http://b/playlist.m3u', 'm3u', '{}')"#,
    )
    .execute(db.writer())
    .await
    .expect("insert b behind the handle's back");
    assert!(
        !db.live_tv_tuner_hosts_exist().await.expect("cached"),
        "the answer is served from memory"
    );
    db.invalidate_live_tv_tuner_hosts();
    assert!(db.live_tv_tuner_hosts_exist().await.expect("reread"));
}

#[tokio::test]
async fn listing_providers_upsert_by_id() {
    let db = db().await;
    let live_tv_listing_providers = db.live_tv_listing_providers().await.expect("empty");
    assert!(
        live_tv_listing_providers.is_empty(),
        "{live_tv_listing_providers:?}"
    );

    db.upsert_live_tv_listing_provider("P2", "xmltv", "/guide/b.xml", "{}")
        .await
        .expect("insert p2");
    db.upsert_live_tv_listing_provider("P1", "xmltv", "/guide/old.xml", "{}")
        .await
        .expect("insert p1");
    db.upsert_live_tv_listing_provider("P1", "schedulesdirect", "", r#"{"u":"x"}"#)
        .await
        .expect("update p1");

    assert_eq!(
        db.live_tv_listing_providers().await.expect("providers"),
        vec![
            ("P1".to_owned(), "schedulesdirect".to_owned(), String::new()),
            (
                "P2".to_owned(),
                "xmltv".to_owned(),
                "/guide/b.xml".to_owned()
            ),
        ]
    );
    // The listing rows never count as tuners.
    assert_eq!(db.live_tv_tuner_count().await.expect("count"), 0);
}
