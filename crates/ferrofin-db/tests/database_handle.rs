//! The [`Database`] handle's own bookkeeping surface: the `FerrofinMeta`
//! key/value table, the `HomeSection` eager-load stand-ins, the consistent
//! `VACUUM INTO` snapshot, and the explicit close the composition root uses
//! around an in-process restart.

use ferrofin_db::entities::display_preferences::HomeSectionEntity;
use ferrofin_db::{Database, SqliteTuning, sql};

/// A migrated in-memory database.
async fn memory_db() -> Database {
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrate");
    db
}

#[tokio::test]
async fn meta_round_trips_and_replaces_on_conflict() {
    let db = memory_db().await;
    assert_eq!(db.meta_get("unset").await.expect("read unset"), None);

    db.meta_set("import_marker", "v1").await.expect("write");
    assert_eq!(
        db.meta_get("import_marker").await.expect("read").as_deref(),
        Some("v1")
    );

    db.meta_set("import_marker", "v2").await.expect("rewrite");
    assert_eq!(
        db.meta_get("import_marker").await.expect("read").as_deref(),
        Some("v2"),
        "a second write to the same key replaces the value"
    );
}

/// Inserts the user + display-preferences pair the `HomeSection` FK needs and
/// returns the display-preferences row id.
async fn display_preferences_row(db: &Database, id: i64, user: &str) -> i64 {
    sql::query(
        r#"INSERT INTO "Users" (
            "Id", "AuthenticationProviderId", "DisplayCollectionsView",
            "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
            "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
            "MaxActiveSessions", "MustUpdatePassword",
            "PasswordResetProviderId", "PlayDefaultAudioTrack",
            "RememberAudioSelections", "RememberSubtitleSelections", "RowVersion",
            "SubtitleMode", "SyncPlayAccess", "Username", "NormalizedUsername"
        ) VALUES (?1, 'auth', 0, 0, 0, 0, 0, 1, 0, ?2, 0, 5, 0, 'reset', 1, 1, 1, 0, 0, 0, ?3, ?4)"#,
    )
    .bind(user)
    .bind(id)
    .bind(format!("user-{id}"))
    .bind(format!("USER-{id}"))
    .execute(db.writer())
    .await
    .expect("insert user");
    sql::query(
        r#"INSERT INTO "DisplayPreferences" ("Id", "ChromecastVersion", "Client",
            "EnableNextVideoInfoOverlay", "ItemId", "ScrollDirection", "ShowBackdrop",
            "ShowSidebar", "SkipBackwardLength", "SkipForwardLength", "UserId")
            VALUES (?1, 0, 'web', 0, '00000000-0000-0000-0000-000000000000', 0, 1, 0, 10, 30, ?2)"#,
    )
    .bind(id)
    .bind(user)
    .execute(db.writer())
    .await
    .expect("insert display preferences");
    id
}

#[tokio::test]
async fn home_sections_are_replaced_wholesale_per_display_preferences_row() {
    let db = memory_db().await;
    let mine = display_preferences_row(&db, 1, "00000000-0000-0000-0000-0000000000A1").await;
    let theirs = display_preferences_row(&db, 2, "00000000-0000-0000-0000-0000000000A2").await;
    let home_sections = db.home_sections(mine).await.expect("empty");
    assert!(home_sections.is_empty(), "{home_sections:?}");

    // Written out of order; read back by `Order`.
    db.replace_home_sections(mine, &[(2, 6), (0, 1), (1, 4)])
        .await
        .expect("write mine");
    db.replace_home_sections(theirs, &[(0, 7)])
        .await
        .expect("write theirs");

    let rows: Vec<(i32, i32)> = db
        .home_sections(mine)
        .await
        .expect("read mine")
        .iter()
        .map(|s: &HomeSectionEntity| (s.order, s.type_))
        .collect();
    assert_eq!(rows, vec![(0, 1), (1, 4), (2, 6)]);

    // A replace clears the OLD set for this row only — the other user's
    // sections are untouched.
    db.replace_home_sections(mine, &[(0, 9)])
        .await
        .expect("rewrite mine");
    let mine_after: Vec<(i32, i32)> = db
        .home_sections(mine)
        .await
        .expect("reread mine")
        .iter()
        .map(|s| (s.order, s.type_))
        .collect();
    assert_eq!(mine_after, vec![(0, 9)]);
    let theirs_after = db.home_sections(theirs).await.expect("reread theirs");
    assert_eq!(theirs_after.len(), 1);
    assert_eq!(i64::from(theirs_after[0].display_preferences_id), theirs);
    assert_eq!(theirs_after[0].type_, 7);

    // Replacing with nothing leaves the row sectionless.
    db.replace_home_sections(mine, &[]).await.expect("clear");
    let home_sections = db.home_sections(mine).await.expect("cleared");
    assert!(home_sections.is_empty(), "{home_sections:?}");
}

/// A Jellyfin database keeps every save's `HomeSection` rows (its controller
/// clears a detached collection, so EF never deletes the old ones). Upstream
/// loads them in `Id` order and keys them by `Order`, so the newest row of an
/// `Order` wins; it must come last here too. Measured on a live Jellyfin 12.2.
#[tokio::test]
async fn duplicate_home_sections_read_back_oldest_first_within_an_order() {
    let db = memory_db().await;
    let prefs = display_preferences_row(&db, 1, "00000000-0000-0000-0000-0000000000A1").await;
    // Three saves, as Jellyfin left them: Ids 6-10, two orders, newest last.
    for (id, order, type_) in [(10, 0, 3), (6, 0, 4), (9, 1, 8), (7, 1, 6), (8, 0, 7)] {
        sql::query(
            r#"INSERT INTO "HomeSection" ("Id", "DisplayPreferencesId", "Order", "Type")
               VALUES (?1, ?2, ?3, ?4)"#,
        )
        .bind(id)
        .bind(prefs)
        .bind(order)
        .bind(type_)
        .execute(db.writer())
        .await
        .expect("insert home section");
    }
    let rows: Vec<(i32, i32)> = db
        .home_sections(prefs)
        .await
        .expect("read")
        .iter()
        .map(|s| (s.order, s.type_))
        .collect();
    assert_eq!(rows, vec![(0, 4), (0, 7), (0, 3), (1, 6), (1, 8)]);
}

#[tokio::test]
async fn snapshot_is_a_complete_copy_and_refuses_an_existing_destination() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}", dir.path().join("live.db").display());
    let db = Database::connect_sized(&url, Some(1))
        .await
        .expect("file connect");
    db.meta_set("snapshot_probe", "present")
        .await
        .expect("write before snapshot");

    // The destination name carries a quote to prove the path is escaped into
    // the statement rather than interpolated raw.
    let dest = dir.path().join("it's-a-backup.db");
    db.snapshot_to(&dest).await.expect("snapshot");
    assert!(dest.exists());

    // Something written AFTER the snapshot must not be in it: it is one
    // transaction's view, not a live mirror.
    db.meta_set("snapshot_probe", "changed-later")
        .await
        .expect("write after snapshot");

    let copy = Database::connect_sized(&format!("sqlite://{}", dest.display()), Some(1))
        .await
        .expect("open the snapshot");
    assert_eq!(
        copy.meta_get("snapshot_probe")
            .await
            .expect("read")
            .as_deref(),
        Some("present"),
        "the snapshot holds the value as of the VACUUM INTO"
    );

    // `VACUUM INTO` never overwrites: a second snapshot onto the same file
    // is an error, not a silent clobber of a good backup.
    let err = db
        .snapshot_to(&dest)
        .await
        .expect_err("existing destination must be refused");
    assert!(
        matches!(err, ferrofin_db::DbError::Sqlx(_)),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn snapshot_runs_while_both_pools_are_busy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}", dir.path().join("live.db").display());
    let db = Database::connect_sized(&url, Some(1))
        .await
        .expect("file connect");
    db.meta_set("snapshot_probe", "committed")
        .await
        .expect("write before snapshot");

    // An open write transaction checks out the one writer connection, as a
    // long scan or a queued progress report does, and a request holds the
    // one reader. The snapshot must queue behind neither: it reads on a
    // connection of its own.
    let mut tx = db.writer().begin_write().await.expect("begin");
    sql::query(
        r#"UPDATE "FerrofinMeta" SET "Value" = 'uncommitted' WHERE "Key" = 'snapshot_probe'"#,
    )
    .execute(&mut *tx)
    .await
    .expect("write inside the transaction");
    let reader = db.pool().acquire().await.expect("hold the reader");

    // The copy of this tiny database takes milliseconds; the failure this
    // guards against is waiting on a pool forever, not slowness.
    let dest = dir.path().join("backup.db");
    tokio::time::timeout(std::time::Duration::from_secs(5), db.snapshot_to(&dest))
        .await
        .expect("the snapshot waited for a pooled connection")
        .expect("snapshot");
    drop(reader);
    tx.commit().await.expect("commit");
    assert_eq!(
        db.meta_get("snapshot_probe")
            .await
            .expect("read the live database")
            .as_deref(),
        Some("uncommitted"),
        "the live database sees the transaction committed after the snapshot"
    );

    let copy = Database::connect_sized(&format!("sqlite://{}", dest.display()), Some(1))
        .await
        .expect("open the snapshot");
    assert_eq!(
        copy.meta_get("snapshot_probe")
            .await
            .expect("read")
            .as_deref(),
        Some("committed"),
        "the snapshot holds the last committed value, not the open transaction's"
    );
}

/// A snapshot and the database's own maintenance (a vacuum and a truncating
/// checkpoint) take turns: a snapshot started mid-maintenance waits for it,
/// and maintenance finds the turn taken while a snapshot runs.
#[tokio::test]
async fn a_snapshot_waits_for_the_maintenance_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}", dir.path().join("live.db").display());
    let db = Database::connect_sized(&url, Some(1))
        .await
        .expect("file connect");
    db.meta_set("snapshot_probe", "committed")
        .await
        .expect("write before snapshot");

    let turn = db.try_maintenance_turn().expect("no snapshot runs");
    assert!(db.try_maintenance_turn().is_none(), "one turn at a time");
    let dest = dir.path().join("backup.db");
    let mut snapshot = tokio::spawn({
        let db = db.clone();
        let dest = dest.clone();
        async move { db.snapshot_to(&dest).await }
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut snapshot)
            .await
            .is_err(),
        "the snapshot waits while maintenance holds the turn"
    );
    assert!(!dest.exists());
    drop(turn);
    snapshot.await.expect("join").expect("snapshot");
    assert!(dest.exists());
    assert!(
        db.try_maintenance_turn().is_some(),
        "the snapshot gave it back"
    );
}

#[tokio::test]
async fn close_is_idempotent_and_observable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}", dir.path().join("close.db").display());
    let db = Database::connect_sized(&url, Some(2))
        .await
        .expect("file connect");
    let clone = db.clone();
    assert!(!db.is_closed());
    // Opens the snapshot pool's connection, so the close below has one to shut.
    db.snapshot_to(&dir.path().join("before-close.db"))
        .await
        .expect("snapshot before close");

    db.close().await;
    assert!(db.is_closed());
    assert!(
        clone.is_closed(),
        "clones share the pools, so closing one closes the handle for every clone"
    );
    // A query on a closed handle fails cleanly rather than hanging.
    assert!(clone.meta_get("anything").await.is_err());
    // The snapshot pool is closed with the others, so no backup connection
    // outlives the handle either.
    assert!(
        clone
            .snapshot_to(&dir.path().join("after-close.db"))
            .await
            .is_err()
    );

    // Closing again is a no-op.
    db.close().await;
    assert!(db.is_closed());

    // And the file reopens with no connection from the previous handle still
    // on it — which is the whole point of closing before a restart.
    let reopened = Database::connect_sized(&url, Some(2))
        .await
        .expect("reopen after close");
    assert!(!reopened.is_closed());
}

/// Runs `n` statements of distinct text on `conn`, then returns how many its
/// statement cache holds, which is at most the cache's capacity.
async fn statements_cached_after(conn: &mut sql::Conn<'_>, n: usize) -> usize {
    for i in 0..n {
        sql::query(sql::AssertSqlSafe(format!("SELECT {i}")))
            .execute(&mut *conn)
            .await
            .expect("select");
    }
    conn.cached_statements_size()
}

/// Each pooled connection, reader and writer, keeps 150 prepared statements
/// by default: with the `IN (…)` lists padded, that holds all of what a browse
/// of the library prepares on a connection, at less memory than 200 (gl-1243).
#[tokio::test]
async fn pooled_connections_keep_150_statements_by_default() {
    assert_eq!(ferrofin_db::DEFAULT_STATEMENT_CACHE_CAPACITY, 150);
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}", dir.path().join("cache.db").display());
    let db = Database::connect_sized(&url, Some(1))
        .await
        .expect("file connect");
    let mut reader = db.pool().acquire().await.expect("reader");
    assert_eq!(statements_cached_after(&mut reader, 300).await, 150);
    let mut writer = db.writer().acquire().await.expect("writer");
    assert_eq!(statements_cached_after(&mut writer, 300).await, 150);
}

/// An `IN (…)` read prepares one statement per padded list length (1, 2, 4,
/// 8, 16 and 32 for lists of 1 to 20 ids), not one per length (gl-1243), and
/// the id the padding repeats still returns its row once.
#[tokio::test]
async fn an_in_list_read_prepares_one_statement_per_padded_length() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}", dir.path().join("lists.db").display());
    let db = Database::connect_sized(&url, Some(1))
        .await
        .expect("file connect");
    let cached = async |db: &Database| {
        let reader = db.pool().acquire().await.expect("reader");
        reader.cached_statements_size()
    };
    let before = cached(&db).await;
    for n in 1..=20 {
        // Ids no row has, then the seeded placeholder row, which pads the list.
        let mut ids: Vec<String> = (1..n)
            .map(|i| format!("{i:08}-0000-0000-0000-000000000000"))
            .collect();
        ids.push(ferrofin_db::PLACEHOLDER_ITEM_ID.to_owned());
        let rows = db.image_parent_rows(&ids).await.expect("read");
        assert_eq!(rows.len(), 1, "{n} ids: the repeated id's row, once");
    }
    assert_eq!(cached(&db).await - before, 6);
}

/// A configured statement cache reaches the reader and the writer pools.
#[tokio::test]
async fn pooled_connections_keep_the_configured_statement_cache() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}", dir.path().join("cache.db").display());
    let db = Database::connect_tuned(&url, Some(1), Some(120), SqliteTuning::default())
        .await
        .expect("file connect");
    let mut reader = db.pool().acquire().await.expect("reader");
    assert_eq!(statements_cached_after(&mut reader, 300).await, 120);
    let mut writer = db.writer().acquire().await.expect("writer");
    assert_eq!(statements_cached_after(&mut writer, 300).await, 120);
}
