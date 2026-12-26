//! The library's item writes leave the same rows on PostgreSQL as on SQLite.
//!
//! Each test makes the same calls on a database of each and compares the rows
//! they leave, value by value: a number is no text, a NULL no empty text, and a
//! `Data` blob the same text. Without a PostgreSQL server
//! ([`TEST_DATABASE_URL`](ferrofin_db::test_support::postgres::TEST_DATABASE_URL))
//! they are skipped.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use ferrofin_core::FerrofinItemPersistenceService;
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql;
use ferrofin_db::store::{datetime_to_db, guid_to_db};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::rows::sorted_rows;
use ferrofin_db::test_support::sqlite_test_db;
use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRekey};
use uuid::Uuid;

const MOVIE: &str = "MediaBrowser.Controller.Entities.Movies.Movie";
const VIDEO: &str = "MediaBrowser.Controller.Entities.Video";

/// The keys a detached history waits under, by the item and user it is of.
const RETENTION_KEYS: &str = r#"SELECT s."ItemId", s."UserId", k."Kind", k."Key"
    FROM "FerrofinUserDataRetentionKeys" k
    JOIN "FerrofinUserDataRetentionSnapshots" s USING ("SnapshotId")"#;

/// A new database of each kind, `None` without a PostgreSQL server.
async fn both() -> Option<[Database; 2]> {
    let server = TestServer::from_env()?;
    Some([sqlite_test_db().await, server.migrated().await.open().await])
}

/// The rows `select` reads, with `now` for a time the calls stamped since `start`.
///
/// A snapshot of detached history has a number that only says when it was taken;
/// [`RETENTION_KEYS`] read as the item and user they are of.
async fn rows(
    db: &Database,
    select: &'static str,
    start: DateTime<Utc>,
) -> Vec<BTreeMap<String, String>> {
    let start = format!("{:?}", datetime_to_db(start));
    let mut rows = sorted_rows(db, select).await;
    for row in &mut rows {
        row.remove("SnapshotId");
        for (name, value) in row {
            if name.contains("Date") && *value != "NULL" && *value >= start {
                "now".clone_into(value);
            }
        }
    }
    rows.sort_unstable();
    rows
}

/// Each of `selects` reads the same rows from both databases, and at least one.
async fn assert_same_rows(both: &[Database; 2], start: DateTime<Utc>, selects: &[&'static str]) {
    for select in selects {
        let [sqlite, postgres] = [
            rows(&both[0], select, start).await,
            rows(&both[1], select, start).await,
        ];
        assert!(!sqlite.is_empty(), "{select} is empty");
        assert_eq!(sqlite.len(), postgres.len(), "{select}: rows");
        for (sqlite, postgres) in sqlite.iter().zip(&postgres) {
            assert_eq!(sqlite, postgres, "{select}: SQLite, PostgreSQL");
        }
    }
}

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// An item with every nullable column empty.
fn bare(n: u128, data: Option<&str>) -> BaseItemEntity {
    BaseItemEntity {
        id: guid_to_db(id(n)),
        type_: MOVIE.to_owned(),
        data: data.map(str::to_owned),
        ..BaseItemEntity::default()
    }
}

/// [`bare`] with an empty text or a zero in each column that a lock leaves open
/// while it is empty.
fn blank(n: u128, data: Option<&str>) -> BaseItemEntity {
    BaseItemEntity {
        name: Some(String::new()),
        clean_name: Some(String::new()),
        sort_name: Some(String::new()),
        production_year: Some(0),
        index_number: Some(0),
        parent_index_number: Some(0),
        ..bare(n, data)
    }
}

/// The row the [`filled`] ones of `seed` name in their columns for another item.
fn parent(seed: i32) -> Uuid {
    id(9_000 + u128::from(seed.unsigned_abs()))
}

/// [`bare`] with every other column filled, each `seed` differently: a folder
/// when it is even, a file when it is odd.
fn filled(n: u128, data: Option<&str>, seed: i32) -> BaseItemEntity {
    let text = |name: &str| Some(format!("{name} é東 {seed}"));
    let number = |by: i64| Some(5_000_000_000 * i64::from(seed) + by);
    let small = |by: i64| Some(i64::from(seed) + by);
    let real = |by: f64| Some(f64::from(seed) + by);
    let on_day = |day: i64| {
        DateTime::from_timestamp(
            1_700_000_000 + 86_400 * (day + 100 * i64::from(seed)),
            1_234_500,
        )
    };
    BaseItemEntity {
        album: text("Album"),
        album_artists: text("AlbumArtists"),
        artists: text("Artists"),
        audio: Some(seed),
        clean_name: text("clean"),
        community_rating: real(0.1),
        critic_rating: real(0.2),
        custom_rating: text("CustomRating"),
        date_created: on_day(1),
        date_last_media_added: on_day(2),
        date_last_refreshed: on_day(3),
        date_modified: on_day(4),
        end_date: on_day(5),
        episode_title: text("EpisodeTitle"),
        external_id: text("ExternalId"),
        external_series_id: text("ExternalSeriesId"),
        external_service_id: text("ExternalServiceId"),
        extra_type: Some(seed),
        forced_sort_name: text("ForcedSortName"),
        genres: text("Genres"),
        height: small(1),
        index_number: small(2),
        inherited_parental_rating_sub_value: small(3),
        inherited_parental_rating_value: small(4),
        is_folder: seed % 2 == 0,
        is_in_mixed_folder: seed % 2 == 1,
        is_movie: seed % 2 == 0,
        is_repeat: seed % 2 == 1,
        is_series: seed % 2 == 0,
        is_virtual_item: seed % 2 == 1,
        lufs: real(0.3),
        media_type: text("MediaType"),
        name: text("Name"),
        normalization_gain: real(0.4),
        official_rating: text("OfficialRating"),
        original_title: text("OriginalTitle"),
        original_language: text("OriginalLanguage"),
        overview: text("Overview"),
        parent_index_number: small(5),
        path: text("/media/Path"),
        // The rows it hangs under are saved before it, for their foreign keys.
        owner_id: Some(guid_to_db(parent(seed))),
        parent_id: Some(guid_to_db(parent(seed))),
        channel_id: Some(guid_to_db(parent(seed))),
        season_id: Some(guid_to_db(parent(seed))),
        series_id: Some(guid_to_db(parent(seed))),
        top_parent_id: Some(guid_to_db(parent(seed))),
        primary_version_id: Some(guid_to_db(parent(seed))),
        preferred_metadata_country_code: text("Country"),
        preferred_metadata_language: text("Language"),
        premiere_date: on_day(6),
        presentation_unique_key: text("key"),
        production_locations: text("ProductionLocations"),
        production_year: small(1999),
        run_time_ticks: number(1),
        season_name: text("SeasonName"),
        series_name: text("SeriesName"),
        series_presentation_unique_key: text("series key"),
        show_id: text("ShowId"),
        size: number(2),
        sort_name: text("SortName"),
        start_date: on_day(7),
        studios: text("Studios"),
        tagline: text("Tagline"),
        tags: text("Tags"),
        total_bitrate: small(6),
        unrated_type: text("UnratedType"),
        width: small(7),
        ..bare(n, data)
    }
}

/// `Data` as a row may hold it: absent, no object, no JSON, and objects whose
/// values differ in type, order and spelling.
const STORED_DATA: [Option<&str>; 12] = [
    None,
    Some(""),
    Some("{}"),
    Some("null"),
    Some("[]"),
    Some("not json"),
    Some(r#"{"VideoType":"VideoFile"}"#),
    Some(r#"{"VideoType":"Dvd","AdditionalParts":["a","b"],"Container":"mkv","Timestamp":5}"#),
    Some(
        r#"{"VideoType":1,"AdditionalParts":"x","Nested":{"a":{"b":[1,"1",null,1.5,true]},"n":null},"Year":1999,"YearText":"1999","Big":12345678901234567890,"Numbers":[1.0,1e3,0.10]}"#,
    ),
    Some(
        r#"{"AdditionalParts":null,"LocalAlternateVersions":["/x"],"HasSubtitles":true,"LyricFiles":["l"],"DefaultVideoStreamIndex":0,"Timestamp":null}"#,
    ),
    Some(
        r#"{"HasSubtitles":false,"DefaultVideoStreamIndex":"0","ShortcutPath":"/a\u0026b","Real":0.1}"#,
    ),
    Some(r#"{"Container":"mp4","Timestamp":"Valid","K":"\ud83d\ude00 \"q\" \\ /","é":"ü"}"#),
];

/// `Data` as a scan sends it, and what it never should.
const SCANNED_DATA: [Option<&str>; 13] = [
    None,
    Some(""),
    Some("{}"),
    Some("[1]"),
    Some("no json"),
    Some(r#"{"VideoType":"VideoFile"}"#),
    // Stored as a number above.
    Some(r#"{"VideoType":"1","Timestamp":"5","DefaultVideoStreamIndex":"0"}"#),
    Some(r#"{"VideoType":"Dvd","AdditionalParts":["a","b"],"LocalAlternateVersions":[]}"#),
    Some(
        r#"{"VideoType":"Iso","AdditionalParts":null,"LocalAlternateVersions":["/x","/y'z"],"Container":"mkv"}"#,
    ),
    Some(
        r#"{"VideoType":2,"AdditionalParts":["q"],"Container":null,"HasSubtitles":true,"DefaultVideoStreamIndex":0}"#,
    ),
    Some(
        r#"{"HasSubtitles":false,"DefaultVideoStreamIndex":3,"LyricFiles":["l","m"],"ShortcutPath":"/a&b","Timestamp":null}"#,
    ),
    Some(r#"{"Timestamp":"None","ShortcutPath":null,"LyricFiles":null}"#),
    Some(r#"{"Timestamp":7,"DefaultVideoStreamIndex":"3"}"#),
];

/// A provider id saved again replaces the one the item had there, and no other.
#[tokio::test]
async fn an_items_provider_ids() {
    let Some(both) = both().await else { return };
    let start = Utc::now();
    let ids = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(provider, value)| ((*provider).to_owned(), (*value).to_owned()))
            .collect()
    };
    for db in &both {
        let store = FerrofinItemPersistenceService::new(db.clone());
        store
            .save_items(&[bare(1, None), bare(2, None)])
            .await
            .expect("items");
        for (item, provider, value) in [
            (1, "Tmdb", "603"),
            (1, "Tmdb", "604"),
            (1, "tmdb", "a key of its own"),
            (1, "Imdb", ""),
            (2, "Tmdb", "603"),
        ] {
            store
                .save_provider_id(id(item), provider, value)
                .await
                .expect("one id");
        }
        store
            .replace_provider_ids(id(2), &ids(&[("Tvdb", "1"), ("Tvdb", "2"), ("É", "ü")]))
            .await
            .expect("all ids");
    }
    assert_same_rows(&both, start, &[r#"SELECT * FROM "BaseItemProviders""#]).await;
}

/// What a scan leaves of a stored row, in each of its two saves, and what a
/// whole save leaves: every pair of blobs, on a locked and an unlocked row,
/// whose other columns are filled, blank or empty, as are the new row's.
#[tokio::test]
async fn the_rows_a_scan_saves() {
    let Some(both) = both().await else { return };
    let start = Utc::now();
    let parents = [9_001, 9_002, 9_003].map(|n| bare(n, None));
    let mut stored = Vec::new();
    // The new rows: of a scan, of a scan that dates the items again, of a whole save.
    let mut scanned = [Vec::new(), Vec::new(), Vec::new()];
    let mut n = 0;
    for (at, data) in STORED_DATA.into_iter().enumerate() {
        for (with, scanned_data) in SCANNED_DATA.into_iter().enumerate() {
            for locked in [false, true] {
                for save in &mut scanned {
                    n += 1;
                    let mut old = match with % 3 {
                        0 => filled(n, data, 1),
                        1 => blank(n, data),
                        _ => bare(n, data),
                    };
                    old.is_locked = locked;
                    stored.push(old);
                    save.push(match at % 4 {
                        0 => filled(n, scanned_data, 2),
                        1 => filled(n, scanned_data, 3),
                        // A file whose date could not be read keeps the stored one.
                        2 => BaseItemEntity {
                            date_modified: None,
                            ..filled(n, scanned_data, 3)
                        },
                        _ => bare(n, scanned_data),
                    });
                }
            }
        }
    }
    for db in &both {
        let store = FerrofinItemPersistenceService::new(db.clone());
        store.save_items(&parents).await.expect("the parents");
        // A scan's own insert, then its update.
        store.save_scanned_items(&stored).await.expect("new rows");
        let [scan, dated, whole] = &scanned;
        store.save_scanned_items(scan).await.expect("a scan");
        store
            .save_scanned_items_with_date_created(dated)
            .await
            .expect("a scan that dates the items again");
        store.save_items(whole).await.expect("a whole save");
    }
    assert_same_rows(&both, start, &[r#"SELECT * FROM "BaseItems""#]).await;
}

/// The users, items and user data the tests below start from: a history with
/// every nullable column empty, one with them filled.
async fn seed_history(db: &Database, items: &[BaseItemEntity], keys: &[(u128, u128, &str, i64)]) {
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(items)
        .await
        .expect("items");
    for user in [100_u128, 200] {
        sql::query(
            r#"INSERT INTO "Users"
               ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
                "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
                "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
                "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
                "MaxActiveSessions", "MustUpdatePassword", "PasswordResetProviderId",
                "PlayDefaultAudioTrack", "RememberAudioSelections",
                "RememberSubtitleSelections", "RowVersion", "SubtitleMode",
                "SyncPlayAccess", "Username", "NormalizedUsername")
               VALUES (?1, '', ?3, ?3, ?3, ?3, ?3, ?3, ?3, ?4, 0, 0, ?3, '', ?3, ?3, ?3, 0, 0, 0,
                       ?2, ?2)"#,
        )
        .bind(guid_to_db(id(user)))
        .bind(format!("USER{user}"))
        .bind(false)
        .bind(i64::try_from(user).expect("small"))
        .execute(db.writer())
        .await
        .expect("a user");
    }
    for &(user, item, key, plays) in keys {
        let full = plays > 1;
        sql::query(
            r#"INSERT INTO "UserData"
               ("ItemId", "UserId", "CustomDataKey", "AudioStreamIndex", "IsFavorite",
                "LastPlayedDate", "Likes", "PlayCount", "PlaybackPositionTicks", "Played",
                "Rating", "SubtitleStreamIndex")
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"#,
        )
        .bind(guid_to_db(id(item)))
        .bind(guid_to_db(id(user)))
        .bind(key)
        .bind(full.then_some(2_i32))
        .bind(full)
        .bind(full.then(|| format!("2026-01-0{plays} 03:04:05.1234567")))
        .bind(full.then_some(plays % 2 == 0))
        .bind(i32::try_from(plays).expect("small"))
        .bind(5_000_000_000 * plays)
        .bind(plays > 0)
        .bind(full.then_some(7.5_f64))
        .bind(full.then_some(-1_i32))
        .execute(db.writer())
        .await
        .expect("user data");
    }
}

/// A deleted item's history waits for it, and comes back with the item: under
/// its own key, and under its provider's where another item had that one.
#[tokio::test]
async fn the_history_of_a_deleted_item() {
    let Some(both) = both().await else { return };
    let start = Utc::now();
    let own: Vec<String> = (0..5).map(|n| id(n).to_string()).collect();
    let keys = [
        (100, 1, own[1].as_str(), 3),
        (100, 1, "603", 3),
        (100, 2, own[2].as_str(), 5),
        (100, 2, "603", 5),
        // Of the two histories that come back for one user, one has no date.
        (200, 1, own[1].as_str(), 1),
        (200, 2, own[2].as_str(), 2),
        // A key that also waits for item 3, which stays away.
        (200, 2, "603", 2),
        (200, 3, "603", 0),
        (200, 3, own[3].as_str(), 0),
        (200, 4, own[4].as_str(), 2),
    ];
    for db in &both {
        let items = [1, 2, 3, 4].map(|n| bare(n, None));
        seed_history(db, &items, &keys).await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        for item in [1, 2] {
            store
                .save_provider_id(id(item), "Tmdb", "603")
                .await
                .expect("a provider id");
        }
        // The second finds what the first left under the key both have.
        for gone in [&[id(3)][..], &[id(1), id(2)]] {
            store.delete_items(gone).await.expect("delete");
        }
    }
    let detached = [
        r#"SELECT * FROM "BaseItems""#,
        r#"SELECT * FROM "UserData""#,
        r#"SELECT * FROM "FerrofinUserDataRetentionSnapshots""#,
        RETENTION_KEYS,
    ];
    assert_same_rows(&both, start, &detached).await;

    for db in &both {
        let store = FerrofinItemPersistenceService::new(db.clone());
        let back = bare(2, None);
        store
            .save_items(std::slice::from_ref(&back))
            .await
            .expect("the item is back");
        store
            .save_provider_id(id(2), "Tmdb", "603")
            .await
            .expect("a provider id");
        store.reattach_user_data(&back).await.expect("reattach");
    }
    assert_same_rows(&both, start, &detached).await;
}

/// What [`an_item_that_takes_another_id`] finds under the ids it moves, beside the
/// history: lists, trickplay and chapter images.
async fn seed_keyed_rows(db: &Database) {
    for (parent, order, child, kind) in [
        // Two lists that become one, each with a first entry.
        (1, 0, 4, 0),
        (2, 0, 5, 0),
        (2, 1, 4, 0),
        // A list with both, the merged one as a version, and one with it alone.
        (4, 0, 1, 0),
        (4, 1, 2, 2),
        (5, 0, 2, 0),
        (5, 1, 7, 2),
    ] {
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, ?2, ?3, ?4)"#,
        )
        .bind(guid_to_db(id(parent)))
        .bind(order)
        .bind(guid_to_db(id(child)))
        .bind(kind)
        .execute(db.writer())
        .await
        .expect("a linked child");
    }
    for (item, width) in [(1, 320), (2, 320), (2, 640)] {
        sql::query(
            r#"INSERT INTO "TrickplayInfos"
               ("ItemId", "Width", "Height", "TileWidth", "TileHeight", "ThumbnailCount",
                "Interval", "Bandwidth")
               VALUES (?1, ?2, 180, 10, 10, 7, 10000, ?3)"#,
        )
        .bind(guid_to_db(id(item)))
        .bind(width)
        .bind(i32::try_from(item).expect("small"))
        .execute(db.writer())
        .await
        .expect("trickplay");
    }
    for (index, path) in ["/data/é_1/a.jpg", "/data/é_10/a.jpg"].iter().enumerate() {
        sql::query(
            r#"INSERT INTO "Chapters"
               ("ItemId", "ChapterIndex", "ImagePath", "StartPositionTicks")
               VALUES (?1, ?2, ?3, 0)"#,
        )
        .bind(guid_to_db(id(1)))
        .bind(i32::try_from(index).expect("small"))
        .bind(*path)
        .execute(db.writer())
        .await
        .expect("a chapter");
    }
}

/// A re-key: everything keyed by the old id follows, and where two rows move to
/// one key the one the rules keep is the same.
#[tokio::test]
async fn an_item_that_takes_another_id() {
    let Some(both) = both().await else { return };
    let start = Utc::now();
    let own: Vec<String> = (0..5).map(|n| id(n).to_string()).collect();
    // Items 1 and 2 are folded into 3; each user has rows that meet.
    let keys = [
        (100, 1, own[1].as_str(), 3),
        (100, 1, "603", 2),
        (100, 2, own[2].as_str(), 4),
        (100, 2, "603", 5),
        (200, 1, own[1].as_str(), 1),
        (200, 2, own[2].as_str(), 2),
        (200, 2, "603", 1),
    ];
    for db in &both {
        let mut items = [4, 1, 2, 5, 6, 7].map(|n| bare(n, None));
        items[1].type_ = VIDEO.to_owned();
        // Versions of 4: what 2 is folded into then is one too, and an extra is not.
        for version in [2, 5] {
            items[version].primary_version_id = Some(guid_to_db(id(4)));
            items[version].owner_id = Some(guid_to_db(id(4)));
        }
        items[3].series_id = Some(guid_to_db(id(1)));
        seed_history(db, &items, &keys).await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        // Both hang under 4, so their ancestor rows meet too.
        for item in [1, 2] {
            store
                .set_ancestors(id(item), &[id(4)])
                .await
                .expect("ancestors");
        }
        store
            .set_ancestors(id(5), &[id(1), id(2)])
            .await
            .expect("a descendant's ancestors");
        // The new kind asks for its own ids anew; the other item keeps its one.
        for item in [1, 4] {
            store
                .save_provider_id(id(item), "Tmdb", "603")
                .await
                .expect("a provider id");
        }
        seed_keyed_rows(db).await;
        let rekey = |from, to, merged, extra| ItemRekey {
            from: id(from),
            to: id(to),
            type_name: MOVIE.to_owned(),
            dirs: vec![("/data/é_1".to_owned(), "/data/é_3".to_owned())],
            merged: vec![id(merged)],
            extra,
        };
        let moves = [rekey(1, 3, 2, false), rekey(6, 8, 7, true)];
        let made = store.rekey_items(&moves).await.expect("re-key");
        assert_eq!(made, moves);
    }
    assert_same_rows(
        &both,
        start,
        &[
            r#"SELECT * FROM "BaseItems""#,
            r#"SELECT * FROM "UserData""#,
            r#"SELECT * FROM "AncestorIds""#,
            r#"SELECT * FROM "BaseItemProviders""#,
            r#"SELECT * FROM "LinkedChildren""#,
            r#"SELECT * FROM "TrickplayInfos""#,
            r#"SELECT * FROM "Chapters""#,
        ],
    )
    .await;
}

/// A detach that has taken its snapshot's number and not committed yet: the
/// epoch waits for it, so whoever reads the new one also sees the rows.
#[tokio::test]
async fn the_detach_epoch_waits_for_an_open_detach() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let (one, other) = (database.open().await, database.open().await);
    seed_history(&one, &[bare(1, None)], &[(100, 1, "603", 1)]).await;
    let store = FerrofinItemPersistenceService::new(other.clone());
    let before = store.user_data_detach_epoch().await.expect("the epoch");

    let mut detach = one.writer().begin_write().await.expect("begin");
    sql::query(
        r#"INSERT INTO "FerrofinUserDataRetentionSnapshots"
           ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount",
            "PlaybackPositionTicks", "Played", "RetentionDate")
           SELECT "ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount",
                  "PlaybackPositionTicks", "Played", ?1 FROM "UserData""#,
    )
    .bind(datetime_to_db(Utc::now()))
    .execute(&mut *detach)
    .await
    .expect("a snapshot");

    let reader = tokio::spawn(async move {
        let epoch = store.user_data_detach_epoch().await.expect("the epoch");
        (
            epoch,
            sorted_rows(
                &other,
                r#"SELECT * FROM "FerrofinUserDataRetentionSnapshots""#,
            )
            .await
            .len(),
        )
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!reader.is_finished(), "it answered during the detach");
    detach.commit().await.expect("commit");
    let (epoch, seen) = reader.await.expect("the reader");
    assert!(epoch > before, "{epoch:?} after {before:?}");
    assert_eq!(seen, 1, "the epoch moved, so its rows are there");
}
