//! Migration 0064 adds `FerrofinIntroSkipperAnalyzedItems`, Intro Skipper
//! 12.0's per-episode analysis record, and fills it from the season states:
//! each episode a state lists for a mode becomes a record under the state's
//! configuration and keep hashes and the version recorded for it, so nothing
//! is analysed again for the move. A list or a version map that does not read
//! gives nothing, as the store read it, and the season states keep their
//! columns, so the previous version's upsert of a state keeps working beside
//! it. The store over the table is `ferrofin-core`'s
//! `intro_skipper_repository`.

use std::borrow::Cow;

use sqlx::migrate::Migrator;

const A: &str = "0000000a-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const B: &str = "0000000b-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const C: &str = "0000000c-cccc-cccc-cccc-cccccccccccc";

/// A season state as the previous version writes it: season, mode, list,
/// hash, keep hash, media versions, sidecar versions.
const STATE: &str = r#"INSERT INTO "FerrofinIntroSkipperSeasonStates"
    ("SeasonId", "Type", "EpisodeIds", "ConfigHash", "KeepHash", "FileVersions", "SubtitleFileVersions")
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#;

/// The previous version's `set_episode_ids`.
const PREVIOUS_UPSERT: &str = r#"INSERT INTO "FerrofinIntroSkipperSeasonStates"
    ("SeasonId", "Type", "EpisodeIds", "ConfigHash", "KeepHash")
    VALUES ('season-1', 0, '[]', 'H9', 'K9')
    ON CONFLICT ("SeasonId", "Type") DO UPDATE SET
        "EpisodeIds" = excluded."EpisodeIds", "ConfigHash" = excluded."ConfigHash",
        "KeepHash" = excluded."KeepHash""#;

type Record = (String, i32, String, Option<i64>, Option<String>);

/// A season state's season, mode, list, hash, keep hash, media versions and
/// sidecar versions.
type State = (
    &'static str,
    i32,
    String,
    &'static str,
    Option<&'static str>,
    String,
    String,
);

#[tokio::test]
#[allow(clippy::too_many_lines)] // the states, then the records they give
async fn each_listed_episode_becomes_a_record_of_its_season_state() {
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
                .filter(|m| m.version < 64)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate!("./migrations")
    };
    before.run(&pool).await.expect("migrations before 0064");
    let upper_b = B.to_uppercase();
    let states: [State; 6] = [
        // Introduction: two episodes, one with a media version.
        (
            "season-1",
            0,
            format!(r#"["{A}","{upper_b}"]"#),
            "H",
            Some("K"),
            format!(r#"{{"{A}":7}}"#),
            "{}".to_owned(),
        ),
        // Recap, detecting from subtitles: the sidecars' version first.
        (
            "season-1",
            2,
            format!(r#"["{A}","{C}"]"#),
            "R",
            None,
            format!(r#"{{"{A}":5,"{C}":"x"}}"#),
            format!(r#"{{"{A}":9}}"#),
        ),
        // A list that does not read, and an element and versions that do
        // not.
        (
            "season-1",
            1,
            "not json".to_owned(),
            "C",
            Some("K"),
            "{}".to_owned(),
            "{}".to_owned(),
        ),
        (
            "season-1",
            3,
            format!(r#"["{A}", 4, "x\"y", "{}"]"#, "-".repeat(36)),
            "P",
            Some("K"),
            "nope".to_owned(),
            "[1]".to_owned(),
        ),
        // An analyzer action's state: no hash, never analysed.
        (
            "season-1",
            4,
            format!(r#"["{A}"]"#),
            "",
            None,
            "{}".to_owned(),
            "{}".to_owned(),
        ),
        // Another season listing the same episode keeps one record.
        (
            "season-2",
            0,
            format!(r#"["{A}"]"#),
            "H",
            Some("K"),
            "{}".to_owned(),
            "{}".to_owned(),
        ),
    ];
    for (season, mode, list, hash, keep, media, sidecars) in states {
        sqlx::query(STATE)
            .bind(season)
            .bind(mode)
            .bind(list)
            .bind(hash)
            .bind(keep)
            .bind(media)
            .bind(sidecars)
            .execute(&pool)
            .await
            .expect("a state");
    }

    full.run(&pool).await.expect("migration 0064");

    let records: Vec<Record> = sqlx::query_as(
        r#"SELECT "ItemId", "Type", "ConfigHash", "FileVersion", "KeepHash"
           FROM "FerrofinIntroSkipperAnalyzedItems" ORDER BY "Type", "ItemId""#,
    )
    .fetch_all(&pool)
    .await
    .expect("records");
    let record = |id: &str, mode, hash: &str, version, keep: Option<&str>| -> Record {
        (
            id.to_owned(),
            mode,
            hash.to_owned(),
            version,
            keep.map(str::to_owned),
        )
    };
    assert_eq!(
        records,
        [
            record(A, 0, "H", Some(7), Some("K")),
            record(B, 0, "H", None, Some("K")),
            record(A, 2, "R", Some(9), None),
            record(C, 2, "R", None, None),
            record(A, 3, "P", None, Some("K")),
        ]
    );

    // The previous version, beside this one, keeps writing its states.
    sqlx::query(PREVIOUS_UPSERT)
        .execute(&pool)
        .await
        .expect("the previous version's write");
    let count: i64 =
        sqlx::query_scalar(r#"SELECT count(*) FROM "FerrofinIntroSkipperAnalyzedItems""#)
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(count, 5, "its writes leave the records");
}
