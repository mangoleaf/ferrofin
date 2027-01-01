//! One library from its first save to its removal: the same calls leave the same
//! rows in every table on PostgreSQL and on SQLite, a write that fails part-way
//! leaves none, and an item only PostgreSQL cannot store costs a scan that item.
//!
//! The tests that compare the two databases are skipped without a PostgreSQL
//! server ([`TEST_DATABASE_URL`](ferrofin_db::test_support::postgres::TEST_DATABASE_URL));
//! the others run on the database it names, or on SQLite.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use ferrofin_core::adoption_repairs;
use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ByNameIdentity, IdDerivation, stored_type_name};
use ferrofin_core::virtual_paths::VirtualPathExpander;
use ferrofin_core::{FerrofinItemPersistenceService, FerrofinVirtualFolderManager, LibraryScanner};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::{BaseItemEntity, item_values_of};
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::rows::{Rows, differences, every_row, sorted_rows};
use ferrofin_db::test_support::writes::{allow_writes, refuse_writes, run_ddl};
use ferrofin_db::test_support::{incompressible, sqlite_test_db, test_db};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType};
use ferrofin_model::entities_media::PlaylistUserPermissions;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::options::ItemImageInfo;
use ferrofin_traits::persistence::{
    ItemPersistenceService as _, ItemRekey, LocalVersionGroup, OwnerExtrasRefresh, PlaylistMember,
    ScannedPlaylist, VersionPromotion,
};
use uuid::Uuid;

// The items of the library, by the number their id is (1 is the placeholder's).
const FILMS: u128 = 2;
const SHOWS: u128 = 3;
const MUSIC: u128 = 4;
const MOVIE: u128 = 11;
const VERSION: u128 = 12;
const OTHER_VERSION: u128 = 13;
const LINKED: u128 = 14;
const TRAILER: u128 = 15;
const VIDEO: u128 = 16;
const VIDEO_TWIN: u128 = 17;
const VIDEO_AS_MOVIE: u128 = 18;
const SERIES: u128 = 21;
const SEASON: u128 = 22;
const EPISODE: u128 = 23;
const ALBUM: u128 = 31;
const SONG: u128 = 32;
const PLAYLIST: u128 = 41;
const BOX_SET: u128 = 42;
const BOX_SET_MOVED: u128 = 44;

const USERS: [u128; 2] = [100, 200];

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn on_day(day: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(1_700_000_000 + 86_400 * day, 1_234_500)
}

fn store(db: &Database) -> FerrofinItemPersistenceService {
    FerrofinItemPersistenceService::new(db.clone()).with_by_name_identity(ByNameIdentity::new(
        &IdDerivation::Jellyfin {
            program_data_path: None,
        },
        "/data/metadata/Genre",
        "/data/metadata/MusicGenre",
        "/data/metadata/Studio",
        "/data/metadata/artists",
    ))
}

/// A row as a scan makes it: `name` at `path`, in `parent`.
fn item(
    n: u128,
    kind: BaseItemKind,
    name: &str,
    path: &str,
    parent: Option<u128>,
) -> BaseItemEntity {
    BaseItemEntity {
        id: guid_to_db(id(n)),
        type_: stored_type_name(kind).expect("a stored kind").to_owned(),
        name: Some(name.to_owned()),
        clean_name: Some(name.to_lowercase()),
        sort_name: Some(name.to_lowercase()),
        path: Some(path.to_owned()),
        parent_id: parent.map(|parent| guid_to_db(id(parent))),
        top_parent_id: parent.map(|_| {
            guid_to_db(id(match n {
                20..30 => SHOWS,
                30..40 => MUSIC,
                _ => FILMS,
            }))
        }),
        presentation_unique_key: Some(id(n).simple().to_string()),
        date_created: on_day(i64::try_from(n).expect("small")),
        date_modified: on_day(1),
        ..BaseItemEntity::default()
    }
}

/// The library's items, each after the rows it names.
fn library() -> Vec<BaseItemEntity> {
    use BaseItemKind::{
        Audio, BoxSet, Episode, Folder, Movie, MusicAlbum, Playlist, Season, Series, Trailer, Video,
    };
    let folder = |mut item: BaseItemEntity| {
        item.is_folder = true;
        item
    };
    let of_series = |mut item: BaseItemEntity| {
        item.series_id = Some(guid_to_db(id(SERIES)));
        item.series_presentation_unique_key = Some(id(SERIES).simple().to_string());
        item.index_number = Some(1);
        item
    };
    let owned = |mut item: BaseItemEntity, version: bool| {
        item.owner_id = Some(guid_to_db(id(MOVIE)));
        item.primary_version_id = version.then(|| guid_to_db(id(MOVIE)));
        item.extra_type = (!version).then_some(2);
        item
    };
    vec![
        folder(item(FILMS, Folder, "films", "/media/films", None)),
        folder(item(SHOWS, Folder, "shows", "/media/shows", None)),
        folder(item(MUSIC, Folder, "music", "/media/music", None)),
        BaseItemEntity {
            genres: Some("Noir|Drama".to_owned()),
            studios: Some("Acmé".to_owned()),
            tags: Some("tag".to_owned()),
            overview: Some("Text with 'quotes' and é東".to_owned()),
            community_rating: Some(7.5),
            run_time_ticks: Some(72_000_000_000),
            data: Some(
                r#"{"LocalAlternateVersions":["/media/films/Film - 4K.mkv","/media/films/Film - HD.mkv"],"VideoType":"VideoFile","Year":1999,"YearText":"1999"}"#
                    .to_owned(),
            ),
            ..item(MOVIE, Movie, "Film", "/media/films/Film.mkv", Some(FILMS))
        },
        owned(
            item(VERSION, Movie, "Film - 4K", "/media/films/Film - 4K.mkv", Some(FILMS)),
            true,
        ),
        owned(
            item(OTHER_VERSION, Movie, "Film - HD", "/media/films/Film - HD.mkv", Some(FILMS)),
            true,
        ),
        item(LINKED, Movie, "Film (cut)", "/media/films/cut/Film.mkv", Some(FILMS)),
        owned(
            item(TRAILER, Trailer, "Film-trailer", "/media/films/Film-trailer.mkv", None),
            false,
        ),
        item(VIDEO, Video, "Home", "/media/films/Home.mkv", Some(FILMS)),
        item(VIDEO_TWIN, Video, "Home", "/media/films/Home.mkv", Some(FILMS)),
        folder(item(SERIES, Series, "Show", "/media/shows/Show", Some(SHOWS))),
        of_series(folder(item(
            SEASON,
            Season,
            "Season 1",
            "/media/shows/Show/Season 1",
            Some(SERIES),
        ))),
        BaseItemEntity {
            season_id: Some(guid_to_db(id(SEASON))),
            parent_index_number: Some(1),
            genres: Some("Heist".to_owned()),
            ..of_series(item(
                EPISODE,
                Episode,
                "Pilot",
                "/media/shows/Show/Season 1/Show S01E01.mkv",
                Some(SEASON),
            ))
        },
        folder(item(ALBUM, MusicAlbum, "Album", "/media/music/Album", Some(MUSIC))),
        BaseItemEntity {
            artists: Some("Ann|Bob".to_owned()),
            album_artists: Some("Ann".to_owned()),
            genres: Some("Ambient".to_owned()),
            ..item(SONG, Audio, "Song", "/media/music/Album/Song.flac", Some(ALBUM))
        },
        folder(item(PLAYLIST, Playlist, "List", "/data/playlists/List", None)),
        folder(item(BOX_SET, BoxSet, "Box", "/data/collections/Box", None)),
    ]
}

/// The row of [`library`] that is `n`.
fn of_library(n: u128) -> BaseItemEntity {
    let wanted = guid_to_db(id(n));
    library()
        .into_iter()
        .find(|item| item.id == wanted)
        .expect("in the library")
}

fn image(kind: ImageType, path: &str) -> ItemImageInfo {
    ItemImageInfo {
        path: path.to_owned(),
        image_type: kind,
        date_modified: on_day(2).expect("a date"),
        width: 1000,
        height: 1500,
        blur_hash: Some("LEHV6nWB2yk8".to_owned()),
    }
}

fn member(n: u128) -> PlaylistMember {
    PlaylistMember {
        item_id: Some(id(n)),
        ..PlaylistMember::default()
    }
}

fn share(user: u128, can_edit: bool) -> PlaylistUserPermissions {
    PlaylistUserPermissions {
        user_id: id(user),
        can_edit,
    }
}

fn provider_ids(ids: &[(&str, &str)]) -> Vec<(String, String)> {
    ids.iter()
        .map(|&(provider, value)| (provider.to_owned(), value.to_owned()))
        .collect()
}

async fn run(db: &Database, statement: &str) {
    sql::query(sql::AssertSqlSafe(statement))
        .execute(db.writer())
        .await
        .unwrap_or_else(|err| panic!("{statement}: {err}"));
}

/// What other parts of the server write beside an item: watch state, streams,
/// chapters, credits, segments, preferences and Intro Skipper's analysis.
#[allow(clippy::too_many_lines)] // one list of writes
async fn save_what_others_write(db: &Database) {
    for user in USERS {
        let key = guid_to_db(id(user));
        run(
            db,
            &format!(
                r#"INSERT INTO "Users"
                   ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
                    "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
                    "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
                    "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
                    "MaxActiveSessions", "MustUpdatePassword", "PasswordResetProviderId",
                    "PlayDefaultAudioTrack", "RememberAudioSelections",
                    "RememberSubtitleSelections", "RowVersion", "SubtitleMode",
                    "SyncPlayAccess", "Username", "NormalizedUsername")
                   VALUES ('{key}', '', FALSE, FALSE, FALSE, FALSE, FALSE, FALSE, FALSE, {user},
                           0, 0, FALSE, '', FALSE, FALSE, FALSE, 0, 0, 0, 'u{user}', 'U{user}')"#
            ),
        )
        .await;
    }
    run(
        db,
        &format!(
            r#"INSERT INTO "Peoples" ("Id", "Name", "PersonType")
               VALUES ('{}', 'In all', 'Actor')"#,
            guid_to_db(id(500))
        ),
    )
    .await;
    for n in [MOVIE, VIDEO, VIDEO_TWIN, EPISODE] {
        let (item, own_key) = (guid_to_db(id(n)), id(n));
        let other = |by: u128| guid_to_db(id(1000 * by + n));
        let [one, two] = USERS.map(|user| guid_to_db(id(user)));
        // Merged with the row of `VIDEO`, which has no date.
        let played = if n == VIDEO_TWIN {
            "'2024-01-17 03:04:05'"
        } else {
            "NULL"
        };
        let mut statements = vec![
            format!(
                r#"INSERT INTO "UserData"
                   ("ItemId", "UserId", "CustomDataKey", "AudioStreamIndex", "IsFavorite",
                    "LastPlayedDate", "Likes", "PlayCount", "PlaybackPositionTicks", "Played",
                    "Rating", "SubtitleStreamIndex")
                   VALUES ('{item}', '{one}', '{own_key}', 2, TRUE, '2024-01-{n} 03:04:05.1234567',
                           TRUE, {n}, 5000000000, TRUE, 7.5, -1),
                          ('{item}', '{two}', '{own_key}', NULL, FALSE, {played}, NULL, 0, 90000000,
                           FALSE, NULL, NULL)"#
            ),
            format!(
                r#"INSERT INTO "AttachmentStreamInfos" ("ItemId", "Index", "Filename")
                   VALUES ('{item}', 0, 'font.ttf')"#
            ),
            format!(r#"INSERT INTO "BaseItemTrailerTypes" ("Id", "ItemId") VALUES (1, '{item}')"#),
            format!(
                r#"INSERT INTO "KeyframeData" ("ItemId", "KeyframeTicks", "TotalDuration")
                   VALUES ('{item}', '[0,5000000000]', 6000000000)"#
            ),
            format!(
                r#"INSERT INTO "Peoples" ("Id", "Name", "PersonType")
                   VALUES ('{}', 'Only in {n}', 'Director')"#,
                other(1)
            ),
            format!(
                r#"INSERT INTO "PeopleBaseItemMap"
                   ("ItemId", "PeopleId", "Role", "ListOrder", "SortOrder")
                   VALUES ('{item}', '{}', '', 0, 0), ('{item}', '{}', 'Self', 1, NULL)"#,
                other(1),
                guid_to_db(id(500))
            ),
            format!(
                r#"INSERT INTO "MediaStreamInfos"
                   ("ItemId", "StreamIndex", "StreamType", "Codec", "IsDefault", "IsExternal",
                    "IsForced", "IsAvc", "Level", "Path")
                   VALUES ('{item}', 0, 1, 'h264', TRUE, FALSE, FALSE, NULL, 4.1, NULL),
                          ('{item}', 1, 2, 'srt', FALSE, TRUE, TRUE, FALSE, NULL,
                           '/data/item/{n}/en.srt')"#
            ),
            format!(
                r#"INSERT INTO "Chapters"
                   ("ItemId", "ChapterIndex", "ImagePath", "Name", "StartPositionTicks")
                   VALUES ('{item}', 0, '/data/item/{n}/0.jpg', 'One', 0)"#
            ),
            format!(
                r#"INSERT INTO "FerrofinPluginOfferedItems" ("PluginId", "ItemId", "OfferedAt")
                   VALUES ('plugin', '{item}', '2024-01-01 00:00:00.0000000')"#
            ),
            format!(
                r#"INSERT INTO "MediaSegments"
                   ("Id", "EndTicks", "ItemId", "SegmentProviderId", "StartTicks", "Type")
                   VALUES ('{}', 5000000000, '{item}', 'provider', 10, 1)"#,
                other(2)
            ),
            format!(
                r#"INSERT INTO "ItemDisplayPreferences"
                   ("Client", "ItemId", "RememberIndexing", "RememberSorting", "SortBy",
                    "SortOrder", "UserId", "ViewType")
                   VALUES ('web', '{item}', FALSE, TRUE, 'Name', 1, '{one}', 0)"#
            ),
            format!(
                r#"INSERT INTO "CustomItemDisplayPreferences"
                   ("Client", "ItemId", "Key", "UserId", "Value")
                   VALUES ('web', '{item}', 'key', '{one}', 'value')"#
            ),
            format!(
                r#"INSERT INTO "FerrofinIntroSkipperSegments"
                   ("ItemId", "Type", "Start", "End", "IsUserProvided")
                   VALUES ('{item}', 0, 1.5, 90, {})"#,
                n == VIDEO_TWIN
            ),
            format!(
                r#"INSERT INTO "FerrofinIntroSkipperTombstones" ("ItemId", "Type", "Start", "End")
                   VALUES ('{item}', 1, 0.5, 9)"#
            ),
            format!(
                r#"INSERT INTO "FerrofinIntroSkipperAnalyzedItems"
                   ("ItemId", "Type", "ConfigHash", "FileVersion")
                   VALUES ('{item}', 0, 'hash', 5000000000)"#
            ),
        ];
        // Two sizes for one of the twins.
        for width in [320, 640].iter().take(if n == VIDEO_TWIN { 2 } else { 1 }) {
            statements.push(format!(
                r#"INSERT INTO "TrickplayInfos"
                   ("ItemId", "Width", "Height", "TileWidth", "TileHeight", "ThumbnailCount",
                    "Interval", "Bandwidth")
                   VALUES ('{item}', {width}, 180, 10, 10, 7, 10000, {n})"#
            ));
        }
        for statement in statements {
            run(db, &statement).await;
        }
    }
    let (season, episode) = (guid_to_db(id(SEASON)), guid_to_db(id(EPISODE)));
    for statement in [
        format!(
            r#"INSERT INTO "FerrofinIntroSkipperSeasonStates" ("SeasonId", "Type", "Action", "EpisodeIds")
               VALUES ('{season}', 0, 2, '["{}"]')"#,
            id(EPISODE)
        ),
        format!(
            r#"INSERT INTO "FerrofinIntroSkipperSeasonOverrides" ("SeasonId", "AnalysisPercent")
               VALUES ('{season}', 30)"#
        ),
        format!(
            r#"INSERT INTO "FerrofinIntroSkipperDisabledEpisodes" ("SeasonId", "EpisodeId")
               VALUES ('{season}', '{episode}')"#
        ),
        // A version somebody merged by hand (`ChildType` 3).
        format!(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES ('{}', 0, '{}', 3)"#,
            guid_to_db(id(MOVIE)),
            guid_to_db(id(LINKED))
        ),
    ] {
        run(db, &statement).await;
    }
}

/// A first scan of the library, and what the rest of the server adds to it.
async fn save(db: &Database) {
    let store = store(db);
    let items = library();
    store.save_scanned_items(&items).await.expect("the items");
    let ids: Vec<Uuid> = items
        .iter()
        .map(|item| Uuid::parse_str(&item.id).expect("an id"))
        .collect();
    store.set_parent_ancestors(&ids).await.expect("ancestors");
    let values: Vec<_> = ids
        .iter()
        .zip(&items)
        .map(|(id, item)| (*id, item_values_of(item)))
        .collect();
    store
        .save_item_values_for_items(&values)
        .await
        .expect("genres, studios, tags and artists");
    store
        .replace_provider_ids_for_items(&[
            (
                id(MOVIE),
                provider_ids(&[("Tmdb", "603"), ("Imdb", "tt603")]),
            ),
            (id(VIDEO), provider_ids(&[("Tmdb", "7")])),
            (id(EPISODE), provider_ids(&[("Tvdb", "9")])),
        ])
        .await
        .expect("provider ids");
    store
        .save_items_images(&[
            (
                id(MOVIE),
                vec![
                    image(ImageType::Primary, "/media/films/Film.jpg"),
                    image(ImageType::Backdrop, "/media/films/Film-1.jpg"),
                    image(ImageType::Backdrop, "/media/films/Film-2.jpg"),
                ],
            ),
            (
                id(VIDEO),
                vec![image(ImageType::Primary, "/data/item/16/poster.jpg")],
            ),
            (
                id(SERIES),
                vec![image(ImageType::Logo, "/media/shows/Show/logo.png")],
            ),
        ])
        .await
        .expect("images");
    store
        .replace_locked_fields(id(MOVIE), &[4, 5])
        .await
        .expect("locked fields");
    save_what_others_write(db).await;
    store
        .sync_local_versions(&[LocalVersionGroup {
            primary: id(MOVIE),
            versions: Some(vec![id(VERSION), id(OTHER_VERSION)]),
            released: Vec::new(),
        }])
        .await
        .expect("versions");
    store
        .sync_scanned_playlists(&[ScannedPlaylist {
            id: id(PLAYLIST),
            members: Some(vec![
                member(SONG),
                member(VIDEO),
                member(MOVIE),
                member(SONG),
            ]),
            from_file: false,
            replace: true,
            shares: Some(vec![share(200, true), share(100, false)]),
        }])
        .await
        .expect("a playlist");
    store
        .merge_box_set_members(id(BOX_SET), &[member(MOVIE), member(VIDEO_TWIN)])
        .await
        .expect("a box set");
    store
        .record_pending_child_metadata(id(SERIES))
        .await
        .expect("pending metadata");
    store
        .record_library_scanned(id(FILMS), "generation")
        .await
        .expect("a scanned library");
}

/// Metadata and artwork edits, and a rescan of files that changed.
#[allow(clippy::too_many_lines)] // one list of writes
async fn edit(db: &Database) {
    let store = store(db);
    let edited = BaseItemEntity {
        name: Some("Film é".to_owned()),
        overview: None,
        genres: Some("Drama|Neo-Noir".to_owned()),
        studios: None,
        official_rating: Some("PG-13".to_owned()),
        ..of_library(MOVIE)
    };
    store
        .save_items(std::slice::from_ref(&edited))
        .await
        .expect("a whole save");
    store
        .save_item_values(id(MOVIE), &item_values_of(&edited))
        .await
        .expect("values");
    store
        .replace_provider_ids(id(MOVIE), &provider_ids(&[("Tmdb", "604"), ("Tvdb", "5")]))
        .await
        .expect("provider ids");
    let field = |name: &str, value: serde_json::Value| {
        serde_json::Map::from_iter([(name.to_owned(), value)])
    };
    for fields in [
        field("DisplayOrder", serde_json::json!("aired")),
        field("Year", serde_json::json!(2000)),
        field("YearText", serde_json::Value::Null),
    ] {
        store
            .merge_data_fields(id(MOVIE), &fields)
            .await
            .expect("a data field");
    }
    store
        .add_locked_fields(id(MOVIE), &[5, 6])
        .await
        .expect("locked fields");
    // Artwork: replaced, added at a place, deleted.
    store
        .set_item_image(
            id(MOVIE),
            &image(ImageType::Primary, "/media/films/new.jpg"),
        )
        .await
        .expect("a poster");
    store
        .set_item_image_at_index(
            id(MOVIE),
            &image(ImageType::Backdrop, "/media/films/Film-3.jpg"),
            1,
        )
        .await
        .expect("a backdrop");
    store
        .delete_item_image(id(MOVIE), ImageType::Backdrop, "/media/films/Film-1.jpg")
        .await
        .expect("an image less");
    store
        .copy_metadata_to_owned_videos(&[id(MOVIE)], true, true)
        .await
        .expect("the versions' metadata");
    store
        .copy_owner_metadata_to_extras(&[OwnerExtrasRefresh {
            owner: id(MOVIE),
            found: Some(vec![id(TRAILER)]),
            changed: true,
            titled: Vec::new(),
        }])
        .await
        .expect("the trailer's metadata");
    // A renamed series names its season and episode, which take its new key.
    let series = BaseItemEntity {
        name: Some("The Show".to_owned()),
        date_modified: on_day(3),
        ..of_library(SERIES)
    };
    store.save_scanned_items(&[series]).await.expect("a rescan");
    store
        .repoint_series_children(id(SERIES), "121361")
        .await
        .expect("the series' key");
    let grown = BaseItemEntity {
        size: Some(5_000_000_000),
        date_modified: on_day(4),
        run_time_ticks: Some(9_000_000_000),
        ..of_library(EPISODE)
    };
    store
        .update_file_facts(&grown, on_day(4))
        .await
        .expect("file facts");
    store
        .update_run_time_ticks(id(SEASON), 9_000_000_000)
        .await
        .expect("a season's length");
    store
        .update_date_last_media_added(id(SERIES), on_day(23))
        .await
        .expect("the last media");
    store
        .set_collection_type(id(FILMS), "movies")
        .await
        .expect("a collection type");
    store
        .stamp_date_last_refreshed(&[id(MOVIE), id(EPISODE)], on_day(30).expect("a date"))
        .await
        .expect("refreshed");
    store.touch_item_updated(id(SONG)).await.expect("touched");
    // The playlist's file changed: other members, in another order.
    store
        .sync_scanned_playlists(&[ScannedPlaylist {
            id: id(PLAYLIST),
            members: Some(vec![member(VIDEO_TWIN), member(SONG)]),
            from_file: false,
            replace: false,
            shares: Some(vec![share(100, true)]),
        }])
        .await
        .expect("a playlist");
    store
        .update_inherited_values()
        .await
        .expect("inherited values");
}

/// Versions merged, one dropped, and the primary's place given to another.
async fn merge(db: &Database) {
    let store = store(db);
    store
        .set_primary_version_id(id(LINKED), Some(id(MOVIE)))
        .await
        .expect("a merged version");
    store
        .drop_version(
            id(MOVIE),
            id(OTHER_VERSION),
            Some("/media/films/Film - HD.mkv"),
        )
        .await
        .expect("a dropped version");
    store
        .promote_version(&VersionPromotion {
            old_primary: id(MOVIE),
            new_primary: id(VERSION),
            local_versions: vec!["/media/films/Film - HD.mkv".to_owned()],
            others: vec![(id(OTHER_VERSION), true), (id(LINKED), false)],
        })
        .await
        .expect("a new primary");
}

/// The move of a home video, stored twice, to the movie it became.
fn became_a_movie() -> ItemRekey {
    ItemRekey {
        from: id(VIDEO),
        to: id(VIDEO_AS_MOVIE),
        type_name: stored_type_name(BaseItemKind::Movie)
            .expect("a stored kind")
            .to_owned(),
        dirs: vec![("/data/item/16".to_owned(), "/data/item/18".to_owned())],
        merged: vec![id(VIDEO_TWIN)],
        extra: false,
    }
}

/// The move of a box set to another id.
fn box_set_moved() -> ItemRekey {
    ItemRekey {
        from: id(BOX_SET),
        to: id(BOX_SET_MOVED),
        type_name: stored_type_name(BaseItemKind::BoxSet)
            .expect("a stored kind")
            .to_owned(),
        dirs: Vec::new(),
        merged: Vec::new(),
        extra: false,
    }
}

async fn bring_back(db: &Database) {
    let store = store(db);
    let box_set = BaseItemEntity {
        id: guid_to_db(id(BOX_SET_MOVED)),
        presentation_unique_key: Some(id(BOX_SET_MOVED).simple().to_string()),
        ..of_library(BOX_SET)
    };
    let [movie, season, episode] = [MOVIE, SEASON, EPISODE].map(of_library);
    let back = [movie, season, episode, box_set];
    store.save_scanned_items(&back).await.expect("the files");
    store
        .replace_provider_ids(id(MOVIE), &provider_ids(&[("Tmdb", "604")]))
        .await
        .expect("provider ids");
    // One as a scan does it, item by item, the others as the pass at boot.
    store.reattach_user_data(&back[0]).await.expect("reattach");
    store.reattach_all_user_data().await.expect("reattach all");
}

/// Both databases hold the same rows `after` the last of `steps`, the first
/// one's. Starts the next step.
async fn assert_same_rows(
    both: &[Database; 2],
    steps: &mut Vec<DateTime<Utc>>,
    after: &str,
) -> Rows {
    let sqlite = every_row(&both[0], steps).await;
    let postgres = every_row(&both[1], steps).await;
    steps.push(Utc::now());
    let differ = differences(&sqlite, &postgres);
    assert!(
        differ.is_empty(),
        "after {after}, SQLite is not PostgreSQL:\n{}",
        differ.join("\n")
    );
    sqlite
}

/// The watch state of item `n`, by user.
fn watch_state(rows: &Rows, n: u128) -> Vec<&BTreeMap<String, String>> {
    let item = format!("{:?}", guid_to_db(id(n)));
    rows["UserData"]
        .iter()
        .filter(|row| row["ItemId"] == item)
        .collect()
}

/// The items whose file is still to be written, as [`every_row`] writes them.
fn stale_files(rows: &Rows) -> Vec<&str> {
    rows["FerrofinStaleContainerFiles"]
        .iter()
        .map(|row| row["ItemId"].as_str())
        .collect()
}

/// A library that is saved, edited, merged, re-keyed, deleted, found again and
/// removed holds the same rows on both databases after each step, in the same
/// order.
#[tokio::test]
async fn a_librarys_life_leaves_the_same_rows() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let both = [sqlite_test_db().await, server.migrated().await.open().await];
    let mut steps = vec![Utc::now()];

    for db in &both {
        // As a server starts: it marks its one-shot repairs as done on both.
        adoption_repairs::run_all(db, &VirtualPathExpander::identity())
            .await
            .expect("the start-up repairs");
        save(db).await;
        // Not in `save`: until its file is written, nothing is merged into the
        // box set, and the test of failed writes merges into it.
        store(db)
            .mark_container_file_stale(id(BOX_SET))
            .await
            .expect("a file still to write");
    }
    let saved = assert_same_rows(&both, &mut steps, "the first save").await;
    // Every table with a foreign key to `BaseItems` holds a row.
    let of_items: Vec<String> = sql::query_scalar(
        r#"SELECT DISTINCT t."name" FROM sqlite_master t, pragma_foreign_key_list(t."name") f
           WHERE t."type" = 'table' AND f."table" = 'BaseItems'"#,
    )
    .fetch_all(both[0].pool())
    .await
    .expect("the tables of an item");
    assert!(of_items.len() > 10, "{of_items:?}");
    for table in of_items {
        assert!(!saved[&table].is_empty(), "the test saves no {table}");
    }

    for db in &both {
        edit(db).await;
    }
    assert_same_rows(&both, &mut steps, "the edits").await;

    for db in &both {
        merge(db).await;
    }
    assert_same_rows(&both, &mut steps, "the merged versions").await;

    for db in &both {
        let moves = [became_a_movie(), box_set_moved()];
        let made = store(db).rekey_items(&moves).await.expect("re-key");
        assert_eq!(made, moves);
    }
    let watched = assert_same_rows(&both, &mut steps, "the re-key").await;
    assert_eq!(watch_state(&watched, VIDEO_AS_MOVIE).len(), 2);
    let moved = format!("{:?}", guid_to_db(id(BOX_SET_MOVED)));
    assert_eq!(stale_files(&watched), [&moved], "it goes with the box set");

    for db in &both {
        let gone = store(db)
            .delete_items(&[MOVIE, SEASON, BOX_SET_MOVED].map(id))
            .await
            .expect("delete");
        assert!(gone.contains(&id(EPISODE)), "with its season: {gone:?}");
    }
    let without = assert_same_rows(&both, &mut steps, "the deletion").await;
    for n in [MOVIE, EPISODE] {
        assert_eq!(watch_state(&without, n).len(), 0);
    }
    assert!(stale_files(&without).is_empty(), "deleted with the box set");

    for db in &both {
        bring_back(db).await;
    }
    let back = assert_same_rows(&both, &mut steps, "the return").await;
    // The database knows nothing newer than the file of a box set found again.
    assert!(stale_files(&back).is_empty(), "found again without a mark");
    for n in [MOVIE, EPISODE] {
        // One row for each user, or more: also under the provider's key.
        let [before, after] = [&watched, &back].map(|rows| {
            let mut states: Vec<_> = watch_state(rows, n)
                .into_iter()
                .map(|row| {
                    let mut state = row.clone();
                    state.remove("CustomDataKey");
                    state
                })
                .collect();
            states.sort_unstable();
            states.dedup();
            states
        });
        assert_eq!(before.len(), 2, "{n}");
        assert_eq!(before, after, "the watch state of {n}");
    }

    for db in &both {
        store(db)
            .delete_items(&[FILMS, SHOWS, MUSIC, PLAYLIST, BOX_SET_MOVED].map(id))
            .await
            .expect("remove the library");
    }
    let empty = assert_same_rows(&both, &mut steps, "the library's removal").await;
    assert!(empty["LinkedChildren"].is_empty() && empty["ItemValues"].is_empty());
    assert_ne!(empty["FerrofinUserDataRetentionSnapshots"].len(), 0);
}

/// `call` fails at the write `event` names of a row `when` is true for, and
/// leaves every row as it was; without the failure it writes.
async fn assert_all_or_nothing<T: Debug>(
    db: &Database,
    (event, when): (&str, &str),
    call: impl AsyncFn() -> Result<T, ServiceError>,
) {
    let before = every_row(db, &[]).await;
    refuse_writes(db, event, when).await;
    let result = call().await;
    allow_writes(db).await;
    let refused = result.expect_err(event).to_string();
    assert!(refused.contains("refused by the test"), "{refused}");
    let left = differences(&before, &every_row(db, &[]).await);
    assert!(left.is_empty(), "{event} left:\n{}", left.join("\n"));
    call().await.expect("the same call, not refused");
    assert_ne!(before, every_row(db, &[]).await, "{event}: the call writes");
}

/// A write of an item's rows that fails after its first statements leaves none
/// of them.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one list of writes
async fn a_failed_write_leaves_the_rows_as_they_were() {
    let db = &test_db().await;
    save(db).await;
    let store = &store(db);
    let is = |column: &str, n: u128| format!(r#"NEW."{column}" = '{}'"#, guid_to_db(id(n)));

    let new_values: Vec<(i32, String)> = [(2, "Drama"), (2, "Western"), (3, "Last")]
        .map(|(kind, value)| (kind, value.to_owned()))
        .to_vec();
    assert_all_or_nothing(
        db,
        (r#"INSERT ON "BaseItems""#, r#"NEW."Name" = 'Last'"#),
        async || store.save_item_values(id(MOVIE), &new_values).await,
    )
    .await;
    assert_all_or_nothing(
        db,
        (
            r#"INSERT ON "BaseItemProviders""#,
            r#"NEW."ProviderId" = 'Tvdb'"#,
        ),
        async || {
            store
                .replace_provider_ids(id(MOVIE), &provider_ids(&[("Imdb", "tt1"), ("Tvdb", "1")]))
                .await
        },
    )
    .await;
    assert_all_or_nothing(
        db,
        (
            r#"INSERT ON "BaseItemImageInfos""#,
            r#"NEW."Path" = '/new/2.jpg'"#,
        ),
        async || {
            let images = ["/new/1.jpg", "/new/2.jpg"].map(|path| image(ImageType::Backdrop, path));
            store.save_item_images(id(MOVIE), &images).await
        },
    )
    .await;
    assert_all_or_nothing(
        db,
        (r#"INSERT ON "BaseItemMetadataFields""#, r#"NEW."Id" = 8"#),
        async || store.replace_locked_fields(id(MOVIE), &[7, 8]).await,
    )
    .await;
    assert_all_or_nothing(
        db,
        (r#"INSERT ON "AncestorIds""#, &is("ParentItemId", SERIES)),
        async || {
            store
                .set_ancestors(id(SONG), &[id(ALBUM), id(SERIES)])
                .await
        },
    )
    .await;
    assert_all_or_nothing(
        db,
        (
            r#"UPDATE OF "PresentationUniqueKey" ON "BaseItems""#,
            "TRUE",
        ),
        async || store.repoint_series_children(id(SERIES), "121361").await,
    )
    .await;

    // A playlist's row and its owner; its shares and its members.
    let playlist = BaseItemEntity {
        id: guid_to_db(id(43)),
        ..of_library(PLAYLIST)
    };
    assert_all_or_nothing(
        db,
        (r#"INSERT ON "FerrofinPlaylists""#, "TRUE"),
        async || {
            store
                .save_scanned_items(std::slice::from_ref(&playlist))
                .await
        },
    )
    .await;
    assert_all_or_nothing(
        db,
        (r#"INSERT ON "LinkedChildren""#, &is("ChildId", EPISODE)),
        async || {
            store
                .sync_scanned_playlists(&[ScannedPlaylist {
                    id: id(PLAYLIST),
                    members: Some(vec![member(VIDEO), member(EPISODE)]),
                    from_file: false,
                    replace: true,
                    shares: Some(Vec::new()),
                }])
                .await
        },
    )
    .await;
    assert_all_or_nothing(
        db,
        (r#"INSERT ON "LinkedChildren""#, &is("ChildId", EPISODE)),
        async || {
            store
                .merge_box_set_members(id(BOX_SET), &[member(VIDEO), member(EPISODE)])
                .await
        },
    )
    .await;

    // The versions: their metadata, one that goes, and a new primary.
    let renamed = BaseItemEntity {
        overview: Some("Another text".to_owned()),
        ..of_library(MOVIE)
    };
    store.save_items(&[renamed]).await.expect("an edit");
    assert_all_or_nothing(
        db,
        (r#"UPDATE ON "BaseItems""#, &is("Id", OTHER_VERSION)),
        async || {
            store
                .copy_metadata_to_owned_videos(&[id(MOVIE)], true, true)
                .await
        },
    )
    .await;
    assert_all_or_nothing(
        db,
        (r#"UPDATE OF "Data" ON "BaseItems""#, "TRUE"),
        async || {
            store
                .drop_version(id(MOVIE), id(LINKED), Some("/media/films/Film - 4K.mkv"))
                .await
        },
    )
    .await;
    assert_all_or_nothing(
        db,
        (r#"UPDATE ON "BaseItems""#, &is("Id", OTHER_VERSION)),
        async || {
            store
                .promote_version(&VersionPromotion {
                    old_primary: id(MOVIE),
                    new_primary: id(VERSION),
                    local_versions: Vec::new(),
                    others: vec![(id(OTHER_VERSION), true)],
                })
                .await
        },
    )
    .await;
    assert_all_or_nothing(
        db,
        (r#"UPDATE ON "BaseItems""#, &is("Id", MOVIE)),
        async || {
            store
                .sync_local_versions(&[LocalVersionGroup {
                    primary: id(VERSION),
                    versions: Some(vec![id(MOVIE)]),
                    released: vec![id(OTHER_VERSION)],
                }])
                .await
        },
    )
    .await;

    // The last statement of a deletion but one; and of the history's return.
    assert_all_or_nothing(
        db,
        (r#"DELETE ON "ItemValues""#, r#"OLD."Value" = 'Heist'"#),
        async || store.delete_items(&[id(SEASON)]).await,
    )
    .await;
    let back = [SEASON, EPISODE].map(of_library);
    store.save_scanned_items(&back).await.expect("the files");
    assert_all_or_nothing(
        db,
        (r#"DELETE ON "FerrofinUserDataRetentionSnapshots""#, "TRUE"),
        async || store.reattach_user_data(&back[1]).await,
    )
    .await;
}

/// A re-key that fails is undone alone: the other moves of the call are made,
/// and it is not among those returned.
#[tokio::test]
async fn a_failed_re_key_leaves_the_rows_as_they_were() {
    let db = &test_db().await;
    save(db).await;
    let store = store(db);
    let before = every_row(db, &[]).await;
    // The last thing a merge does to the row it folds in.
    refuse_writes(
        db,
        r#"DELETE ON "BaseItems""#,
        &format!(r#"OLD."Id" = '{}'"#, guid_to_db(id(VIDEO_TWIN))),
    )
    .await;
    let refused = became_a_movie();
    let made = store.rekey_items(std::slice::from_ref(&refused)).await;
    assert_eq!(made.expect("the call itself succeeds").len(), 0);
    let left = differences(&before, &every_row(db, &[]).await);
    assert!(left.is_empty(), "{}", left.join("\n"));

    let other = ItemRekey {
        from: id(LINKED),
        to: id(19),
        merged: Vec::new(),
        dirs: Vec::new(),
        ..became_a_movie()
    };
    let made = store
        .rekey_items(&[refused.clone(), other.clone()])
        .await
        .expect("re-key");
    assert_eq!(made, [other]);
    allow_writes(db).await;
    let made = store
        .rekey_items(std::slice::from_ref(&refused))
        .await
        .expect("re-key");
    assert_eq!(made, [refused]);
}

/// Of several rows a lookup by name or by path could return, it returns the one
/// Jellyfin 12.4 does, or the oldest where Jellyfin has no order, wherever an
/// update has moved them.
#[tokio::test]
async fn a_lookup_that_finds_several_rows() {
    let db = &test_db().await;
    let store = store(db);
    let artist = |n, sort: &str, parent| BaseItemEntity {
        clean_name: Some("ann".to_owned()),
        sort_name: Some(sort.to_owned()),
        ..item(
            n,
            BaseItemKind::MusicArtist,
            "Ann",
            "/media/music/Ann",
            parent,
        )
    };
    store
        .save_items(&[
            item(MUSIC, BaseItemKind::Folder, "music", "/media/music", None),
            artist(50, "a", None),
            artist(51, "c", Some(MUSIC)),
            artist(53, "b", Some(MUSIC)),
            artist(52, "b", Some(MUSIC)),
        ])
        .await
        .expect("artists");
    // An update moves a row to another place in a PostgreSQL table.
    store.touch_item_updated(id(53)).await.expect("touched");
    let found = store
        .by_name_item_id(BaseItemKind::MusicArtist, "Ann")
        .await;
    assert_eq!(
        found.expect("a lookup"),
        Some(id(53)),
        "with a folder, by sort name, the oldest"
    );
    let with_folder = [51, 52, 53].map(id);
    store.delete_items(&with_folder).await.expect("delete");
    let found = store
        .by_name_item_id(BaseItemKind::MusicArtist, "Ann")
        .await;
    assert_eq!(found.expect("a lookup"), Some(id(50)));

    // Written alike once cleaned.
    let genre = |n, name: &str, parent| BaseItemEntity {
        clean_name: Some("sci fi".to_owned()),
        ..item(n, BaseItemKind::Genre, name, "/data/metadata/Genre", parent)
    };
    store
        .save_items(&[genre(55, "Sci-Fi", None), genre(54, "Sci Fi", Some(MUSIC))])
        .await
        .expect("genres");
    store.touch_item_updated(id(55)).await.expect("touched");
    let found = store.by_name_item_id(BaseItemKind::Genre, "Sci-Fi").await;
    assert_eq!(found.expect("a lookup"), Some(id(55)), "the oldest");

    let at_one_path = |n, sort: &str, day| BaseItemEntity {
        sort_name: Some(sort.to_owned()),
        date_created: on_day(day),
        ..item(
            n,
            BaseItemKind::Movie,
            "Film",
            "/media/films/Film.mkv",
            None,
        )
    };
    store
        .save_items(&[
            of_library(PLAYLIST),
            at_one_path(60, "a", 1),
            at_one_path(61, "c", 2),
            at_one_path(63, "b", 2),
            at_one_path(62, "b", 2),
        ])
        .await
        .expect("films");
    store.touch_item_updated(id(63)).await.expect("touched");
    let by_path = PlaylistMember {
        path: Some("/media/films/Film.mkv".to_owned()),
        ..PlaylistMember::default()
    };
    store
        .sync_scanned_playlists(&[ScannedPlaylist {
            id: id(PLAYLIST),
            members: Some(vec![by_path]),
            from_file: true,
            replace: true,
            shares: None,
        }])
        .await
        .expect("a playlist");
    let children = sorted_rows(db, r#"SELECT "ChildId" FROM "LinkedChildren""#).await;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0]["ChildId"], format!("{:?}", guid_to_db(id(63))));
}

/// The error of a save that fails says which item it was, and no address that
/// may hold a token.
#[tokio::test]
async fn a_failed_save_names_its_item() {
    let db = &test_db().await;
    let store = store(db);
    refuse_writes(db, r#"INSERT ON "BaseItems""#, "TRUE").await;
    let long = format!("/media/{}/films/Film.mkv", "x".repeat(200));
    let film = item(101, BaseItemKind::Movie, "Film", &long, None);
    let channel = item(
        102,
        BaseItemKind::LiveTvChannel,
        "Channel 1",
        "http://tuner/stream?token=secret",
        None,
    );
    let list = item(
        103,
        BaseItemKind::Playlist,
        "List",
        "/data/playlists/List",
        None,
    );
    for (item, named) in [
        (film, "(films/Film.mkv)"),
        (channel, "(Channel 1)"),
        (list, "(playlists/List)"),
    ] {
        let err = store
            .save_items(std::slice::from_ref(&item))
            .await
            .expect_err("refused")
            .to_string();
        assert!(err.contains(&item.id) && err.contains(named), "{err}");
        assert!(!err.contains("secret") && !err.contains("xxx"), "{err}");
    }
}

/// A path almost as long as Linux takes is stored on both databases by the first scan
/// and by the second. Only on Linux: other systems take no path that long.
#[tokio::test]
async fn a_path_of_4000_bytes_is_scanned() {
    let server = TestServer::from_env().filter(|_| cfg!(target_os = "linux"));
    let Some(server) = server else {
        return;
    };
    let tmp = tempfile::tempdir().expect("a directory");
    let films = tmp.path().join("films");
    // Some 4,000 bytes in all; Linux takes 4,095.
    let names = incompressible(4_000);
    let mut long = PathBuf::from(&films);
    let mut at = 0;
    while long.as_os_str().len() < 3_700 {
        long.push(&names[at..at + 200]);
        at += 200;
    }
    let rest = 4_000 - long.as_os_str().len() - "/.mkv".len();
    let long = long.join(format!("{}.mkv", &names[at..at + rest.min(250)]));
    let ordinary = films.join("Film (1999)").join("Film (1999).mkv");
    for file in [&long, &ordinary] {
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("directories");
        std::fs::write(file, "").expect("a file");
    }

    for (name, db) in [
        ("sqlite", sqlite_test_db().await),
        ("postgres", server.migrated().await.open().await),
    ] {
        let persistence = Arc::new(store(&db));
        let folders: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join(name))
                .with_item_store(persistence.clone()),
        );
        folders
            .add_virtual_folder(
                "Films",
                Some(CollectionTypeOptions::movies),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: films.to_string_lossy().into_owned(),
                    }],
                    ..LibraryOptions::default()
                },
            )
            .await
            .expect("a library");
        let scanner = LibraryScanner::new(
            folders,
            Arc::new(FerrofinFileSystem::new()),
            persistence.clone(),
        );
        for scan in ["first", "second"] {
            scanner.scan_all().await.expect(scan);
            let paths: Vec<String> = sql::query_scalar(
                r#"SELECT "Path" FROM "BaseItems" WHERE "MediaType" = 'Video' ORDER BY "Path""#,
            )
            .fetch_all(db.pool())
            .await
            .expect("the videos");
            let mut stored = [&ordinary, &long].map(|path| path.to_string_lossy().into_owned());
            stored.sort_unstable();
            assert_eq!(paths, stored, "the {scan} scan on {name}");
        }
        // A name that long is refused on PostgreSQL. The error names the item and
        // not its whole text, and by its kind a guide refresh leaves out that row alone.
        let long = long.to_string_lossy();
        let film = item(MOVIE, BaseItemKind::Movie, &long, "/media/Long.mkv", None);
        let saved = persistence.save_items(std::slice::from_ref(&film)).await;
        assert_eq!(saved.is_ok(), name == "sqlite", "{saved:?}");
        if let Err(err) = saved {
            let too_long =
                matches!(&err, ServiceError::Db(cause) if cause.is_too_long_for_an_index());
            assert!(too_long, "{err:?}");
            let err = err.to_string();
            assert!(err.contains(&film.id) && err.len() < 1_000, "{err}");
        }
    }
}

/// A scan has PostgreSQL gather statistics once it has stored as many items new to a
/// library as the setting says, a library added again included, and on every table:
/// without them lists take seconds. With fewer it does not, nor for items stored before.
/// A failure costs a scan one warning, and it goes on.
#[tokio::test]
async fn a_scan_that_fills_a_library_gathers_statistics() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("a directory");
    let db = server.migrated().await.open().await;
    let persistence = Arc::new(store(&db));
    let folders: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(tmp.path().join("root"))
            .with_item_store(persistence.clone()),
    );
    let scanner = LibraryScanner::new(
        folders.clone(),
        Arc::new(FerrofinFileSystem::new()),
        persistence,
    )
    .with_statistics_after_items(100);
    let scan = async |libraries: &[(&str, usize)]| {
        for &(name, photos) in libraries {
            let media = tmp.path().join(name);
            std::fs::create_dir_all(&media).expect("a library's directory");
            for n in 0..photos {
                std::fs::write(media.join(format!("{n}.jpg")), "").expect("a file");
            }
            let options = LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: media.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            };
            folders
                .add_virtual_folder(name, Some(CollectionTypeOptions::homevideos), &options)
                .await
                .expect("a library");
        }
        let log = tmp.path().join("log");
        let file = std::sync::Mutex::new(std::fs::File::create(&log).expect("a log"));
        let subscriber = tracing_subscriber::fmt().with_writer(file).finish();
        let logging = tracing::subscriber::set_default(subscriber);
        let outcome = scanner.scan_all().await.expect("a scan");
        drop(logging);
        let photos = libraries.iter().map(|(_, photos)| photos).sum();
        assert!(outcome.created >= photos, "{outcome:?}");
        // One number when every table was analyzed as often as the others.
        let gathered: Vec<i64> =
            sql::query_scalar("SELECT DISTINCT analyze_count FROM pg_stat_user_tables ORDER BY 1")
                .fetch_all(db.pool())
                .await
                .expect("PostgreSQL's counters");
        let log = std::fs::read_to_string(&log).expect("the log");
        let failed = log.matches("could not gather statistics").count();
        (outcome.updated, (gathered, failed))
    };

    // Off, because a table that autovacuum is at work on is skipped, and not counted.
    run_ddl(
        &db,
        "DO $$ DECLARE t regclass; BEGIN
             FOR t IN SELECT relid FROM pg_stat_user_tables LOOP
                 EXECUTE format('ALTER TABLE %s SET (autovacuum_enabled = false)', t);
             END LOOP;
         END $$",
    )
    .await;
    let small = [("Small", 99), ("Small too", 99)];
    assert_eq!(scan(&small).await.1, (vec![0], 0));
    let large = [("Large", 100), ("Large too", 100)];
    assert_eq!(scan(&large).await.1, (vec![2], 0), "each library");
    for n in 0..100 {
        std::fs::write(tmp.path().join(format!("Large/{n}.jpg")), "changed").expect("a file");
    }
    let (saved_again, gathered) = scan(&[]).await;
    assert!(saved_again >= 100, "{saved_again}");
    assert_eq!(gathered, (vec![2], 0), "nothing new");
    folders
        .remove_virtual_folder("Large")
        .await
        .expect("the library goes");
    assert_eq!(scan(&[("Large", 100)]).await.1, (vec![3], 0));

    // ANALYZE computes the expression, which fails; no write does. The tables whose names
    // come before `BaseItems` were done by then.
    run_ddl(
        &db,
        r#"CREATE FUNCTION breaks(id text) RETURNS text IMMUTABLE LANGUAGE plpgsql
           AS $$ BEGIN RAISE EXCEPTION 'broken'; END $$;
           CREATE STATISTICS broken ON (breaks("Id")) FROM "BaseItems""#,
    )
    .await;
    let broken = [("Broken", 100), ("Broken too", 100)];
    assert_eq!(scan(&broken).await.1, (vec![3, 4], 1));
}
