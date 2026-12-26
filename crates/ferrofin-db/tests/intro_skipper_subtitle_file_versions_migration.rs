//! Migration 0062 adds `SubtitleFileVersions` to
//! `FerrofinIntroSkipperSeasonStates`, the sidecar versions Intro Skipper's
//! subtitle detection records per episode. It only adds the column: a season
//! state keeps its row and reads as having none, and the previous version's
//! upsert of a state, which never names the column, keeps working beside it
//! and leaves the versions as it finds them. The store over the table is
//! `ferrofin-core`'s `intro_skipper_repository`.

use std::borrow::Cow;

use sqlx::migrate::Migrator;

const SEASON: &str = "0000000a-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

/// The previous version's `set_episode_ids`.
const PREVIOUS_UPSERT: &str = r#"INSERT INTO "FerrofinIntroSkipperSeasonStates"
    ("SeasonId", "Type", "EpisodeIds", "ConfigHash", "KeepHash")
    VALUES (?1, 2, '["0000000b-bbbb-bbbb-bbbb-bbbbbbbbbbbb"]', ?2, 'K')
    ON CONFLICT ("SeasonId", "Type") DO UPDATE SET
        "EpisodeIds" = excluded."EpisodeIds", "ConfigHash" = excluded."ConfigHash",
        "KeepHash" = excluded."KeepHash""#;

#[tokio::test]
async fn the_versions_are_added_empty_beside_the_previous_versions_writes() {
    // `Database` registers the SQL functions earlier migrations call.
    let db = ferrofin_db::Database::connect_in_memory()
        .await
        .expect("database");
    let pool = db.sqlite_pool().expect("SQLite").clone();
    let full = sqlx::migrate!("./migrations");
    let before = Migrator {
        migrations: Cow::Owned(
            full.migrations
                .iter()
                .filter(|m| m.version < 62)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate!("./migrations")
    };
    before.run(&pool).await.expect("migrations before 0062");
    sqlx::query(PREVIOUS_UPSERT)
        .bind(SEASON)
        .bind("H1")
        .execute(&pool)
        .await
        .expect("a state");

    full.run(&pool).await.expect("migration 0062");

    let column: (String, i32, Option<String>) = sqlx::query_as(
        r#"SELECT "type", "notnull", "dflt_value"
           FROM pragma_table_info('FerrofinIntroSkipperSeasonStates')
           WHERE "name" = 'SubtitleFileVersions'"#,
    )
    .fetch_one(&pool)
    .await
    .expect("the column");
    assert_eq!(column, ("TEXT".to_owned(), 1, Some("'{}'".to_owned())));
    let versions = || async {
        sqlx::query_as::<_, (String, String)>(
            r#"SELECT "ConfigHash", "SubtitleFileVersions" FROM "FerrofinIntroSkipperSeasonStates""#,
        )
        .fetch_one(&pool)
        .await
        .expect("the state")
    };
    assert_eq!(versions().await, ("H1".to_owned(), "{}".to_owned()));

    // This version records versions; the previous one, beside it, keeps
    // writing the state and leaves them.
    sqlx::query(r#"UPDATE "FerrofinIntroSkipperSeasonStates" SET "SubtitleFileVersions" = ?1"#)
        .bind(r#"{"0000000b-bbbb-bbbb-bbbb-bbbbbbbbbbbb":7}"#)
        .execute(&pool)
        .await
        .expect("versions");
    sqlx::query(PREVIOUS_UPSERT)
        .bind(SEASON)
        .bind("H2")
        .execute(&pool)
        .await
        .expect("the previous version's write");
    assert_eq!(
        versions().await,
        (
            "H2".to_owned(),
            r#"{"0000000b-bbbb-bbbb-bbbb-bbbbbbbbbbbb":7}"#.to_owned()
        )
    );
}
