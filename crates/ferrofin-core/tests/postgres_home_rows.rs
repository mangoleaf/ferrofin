//! People, Next Up, Latest, similar items and what a search finds come in the same
//! order from PostgreSQL as from SQLite.
//!
//! Each test stores the same rows in a database of each kind, edits some of them
//! (PostgreSQL moves an edited row to the end of its table) and compares the
//! lists. Without a PostgreSQL server
//! ([`TEST_DATABASE_URL`](ferrofin_db::test_support::postgres::TEST_DATABASE_URL))
//! they are skipped.

use std::collections::HashSet;
use std::fmt::Debug;
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use ferrofin_core::item_type_lookup::{IdDerivation, person_item_id, stored_type_name};
use ferrofin_core::kinds::sort_name_for;
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinNextUpService,
    FerrofinPeopleRepository, FerrofinSimilarItemsManager, FerrofinUserManager, ItemTypeLookup,
};
use ferrofin_db::entities::base_items::{BaseItemEntity, PeopleEntity};
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::enums::ItemValueType;
use ferrofin_db::store::{datetime_to_db, guid_to_db};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::rows::sorted_rows;
use ferrofin_db::test_support::sqlite_test_db;
use ferrofin_db::{Database, sql};
use ferrofin_model::data::{BaseItemKind, CollectionType, MediaType};
use ferrofin_model::dto::SortOrder;
use ferrofin_model::entities::ImageType;
use ferrofin_model::live_tv::ItemSortBy;
use ferrofin_traits::library::{SearchProviderQuery, SimilarItemsManager as _, UserManager as _};
use ferrofin_traits::options::{
    DtoOptions, InternalItemsQuery, InternalPeopleQuery, ItemImageInfo,
};
use ferrofin_traits::persistence::{
    ItemPersistenceService as _, ItemRepository as _, NextUpEpisode, NextUpEpisodeBatchResult,
    NextUpService as _, PeopleRepository as _,
};
use ferrofin_util::string_extensions::get_clean_value;
use rstest::rstest;
use uuid::Uuid;

/// `calls` returns the same from a new database of each kind.
async fn assert_same<T: Debug + PartialEq>(calls: impl AsyncFn(Database) -> T) {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let sqlite = calls(sqlite_test_db().await).await;
    let postgres = calls(server.migrated().await.open().await).await;
    assert_eq!(sqlite, postgres, "SQLite, PostgreSQL");
}

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// A library's id.
fn library(n: u128) -> Uuid {
    id(0xF000 + n)
}

fn hour(n: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).expect("a time") + TimeDelta::hours(n)
}

/// An item of library `top`, added at `added`.
fn item(n: u128, kind: BaseItemKind, name: &str, top: Uuid, added: i64) -> BaseItemEntity {
    let video = matches!(kind, BaseItemKind::Movie | BaseItemKind::Episode);
    BaseItemEntity {
        id: guid_to_db(id(n)),
        type_: stored_type_name(kind).expect("a stored type").to_owned(),
        name: Some(name.to_owned()),
        top_parent_id: Some(guid_to_db(top)),
        date_created: Some(hour(added)),
        media_type: video.then(|| "Video".to_owned()),
        is_folder: !video,
        ..BaseItemEntity::default()
    }
}

/// Episode `season`x`number` of the series `show`, added with it.
fn episode(n: u128, show: &BaseItemEntity, season: i64, number: i64) -> BaseItemEntity {
    BaseItemEntity {
        parent_index_number: Some(season),
        index_number: Some(number),
        series_id: Some(show.id.clone()),
        series_name: show.name.clone(),
        series_presentation_unique_key: Some(show.id.clone()),
        top_parent_id: show.top_parent_id.clone(),
        date_created: show.date_created,
        ..item(n, BaseItemKind::Episode, "Episode", Uuid::nil(), 0)
    }
}

async fn save(db: &Database, items: &[BaseItemEntity]) {
    let store = FerrofinItemPersistenceService::new(db.clone());
    store.save_items(items).await.expect("save");
}

/// Edits every third of `items`.
async fn edit_some(db: &Database, items: &[BaseItemEntity]) {
    for item in items.iter().step_by(3) {
        sql::query(r#"UPDATE "BaseItems" SET "Tagline" = 'edited' WHERE "Id" = ?1"#)
            .bind(&item.id)
            .execute(db.writer())
            .await
            .expect("edit");
    }
}

async fn user(db: &Database) -> Arc<UserEntity> {
    let users = FerrofinUserManager::new(db.clone());
    Arc::new(users.create_user("viewer").await.expect("user"))
}

/// `user`'s row for an item: watched at `played`, or a favourite.
async fn user_data(db: &Database, user: &UserEntity, item: &str, played: Option<DateTime<Utc>>) {
    sql::query(
        r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
             "LastPlayedDate", "PlayCount", "PlaybackPositionTicks", "Played")
           VALUES (?1, ?2, ?1, ?3, ?4, 0, 0, ?5)"#,
    )
    .bind(item)
    .bind(&user.id)
    .bind(played.is_none())
    .bind(played.map(datetime_to_db))
    .bind(played.is_some())
    .execute(db.writer())
    .await
    .expect("user data");
}

fn repository(db: &Database) -> FerrofinItemRepository {
    FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()))
}

/// The people of `db`, their items' ids derived from the folder returned last,
/// which is in `data`.
fn people(db: &Database, data: &Path) -> (FerrofinPeopleRepository, IdDerivation, String) {
    let derivation = IdDerivation::Jellyfin {
        program_data_path: Some(data.to_string_lossy().into_owned()),
    };
    let folder = data.join("People").to_string_lossy().into_owned();
    let people =
        FerrofinPeopleRepository::new(db.clone()).with_identity(derivation.clone(), folder.clone());
    (people, derivation, folder)
}

/// Names whose case, accents or first letter a database could read its own way.
const NAMES: [&str; 18] = [
    "Zoë Ash",
    "zed",
    "Émile Å",
    "emile",
    "Emile Z",
    "İpek",
    "ipek",
    "Ipek Z",
    "ıpek",
    "Straße",
    "STRASSE",
    "straßf",
    "ßeta",
    "Åsa",
    "asa",
    "A_b",
    "a%b",
    "東京",
];

#[tokio::test]
async fn people_come_in_one_order() {
    assert_same(async |db| {
        save(&db, &[item(1, BaseItemKind::Movie, "Film", library(1), 0)]).await;
        let data = tempfile::tempdir().expect("a folder");
        let (people, ..) = people(&db, data.path());
        let cast = NAMES.map(|name| PeopleEntity {
            name: name.to_owned(),
            person_type: Some("Actor".to_owned()),
            ..PeopleEntity::default()
        });
        people.update_people(id(1), &cast).await.expect("cast");
        let user = user(&db).await;
        let persons: Vec<BaseItemEntity> =
            sql::query_as(r#"SELECT * FROM "BaseItems" WHERE "Type" = ?1 ORDER BY "Id""#)
                .bind(stored_type_name(BaseItemKind::Person).expect("a stored type"))
                .fetch_all(db.pool())
                .await
                .expect("persons");
        edit_some(&db, &persons).await;
        for person in persons.iter().step_by(2) {
            user_data(&db, &user, &person.id, None).await;
        }

        let page = |start: i32| InternalPeopleQuery {
            start_index: Some(start),
            limit: 5,
            must_have_item: true,
            ..InternalPeopleQuery::default()
        };
        let text = |text: &str| Some(text.to_owned());
        let queries = vec![
            page(0),
            page(5),
            page(10),
            page(14),
            InternalPeopleQuery {
                name_starts_with_or_greater: text("i"),
                ..page(2)
            },
            InternalPeopleQuery {
                name_less_than: text("S"),
                ..page(2)
            },
            InternalPeopleQuery {
                name_starts_with: text("e"),
                ..page(0)
            },
            InternalPeopleQuery {
                name_starts_with: text("İ"),
                ..page(0)
            },
            InternalPeopleQuery {
                name_contains: text("ß"),
                ..page(0)
            },
            InternalPeopleQuery {
                user_id: Uuid::parse_str(&user.id).ok(),
                is_favorite: Some(true),
                limit: 0,
                ..page(0)
            },
            InternalPeopleQuery {
                item_id: id(1),
                ..InternalPeopleQuery::default()
            },
        ];
        let mut answers = Vec::new();
        for query in &queries {
            let page = people.get_people(query).await.expect("people");
            assert!(!page.items.is_empty(), "{query:?}");
            let names: Vec<String> = page.items.into_iter().map(|person| person.name).collect();
            answers.push((persons.len(), names, page.total_record_count));
        }
        answers
    })
    .await;
}

/// Two persons of one name become one, which keeps its own where both had user
/// data of one key.
#[tokio::test]
async fn two_persons_become_one() {
    assert_same(async |db| {
        let data = tempfile::tempdir().expect("a folder");
        let (people, derivation, folder) = people(&db, data.path());
        let kept = person_item_id(&derivation, &folder, "Uma").expect("an id");
        let user = user(&db).await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        for (n, person) in (0_i32..).zip([id(0xA1), kept, id(0xA2)]) {
            let row = BaseItemEntity {
                id: guid_to_db(person),
                top_parent_id: None,
                ..item(0, BaseItemKind::Person, "Uma", library(1), 0)
            };
            save(&db, std::slice::from_ref(&row)).await;
            user_data(&db, &user, &row.id, Some(hour(i64::from(n)))).await;
            let image = ItemImageInfo {
                path: format!("/image-{n}.jpg"),
                image_type: ImageType::Primary,
                date_modified: hour(0),
                width: n,
                height: n,
                blur_hash: Some(format!("hash-{n}")),
            };
            let saved = store.save_item_images(person, &[image]).await;
            saved.expect("image");
        }
        sql::query(r#"UPDATE "UserData" SET "CustomDataKey" = 'uma'"#)
            .execute(db.writer())
            .await
            .expect("one key");

        let merged = people.unify_person_identities().await.expect("unify");
        assert_eq!(merged, 2);

        let mut tables = Vec::new();
        for (select, count) in [
            (
                r#"SELECT "Id", "Name", "SortName", "PresentationUniqueKey", "DateCreated"
                   FROM "BaseItems" WHERE "Name" = 'Uma'"#,
                1,
            ),
            (
                r#"SELECT "ItemId", "CustomDataKey", "LastPlayedDate", "Played" FROM "UserData""#,
                1,
            ),
            (
                r#"SELECT "ItemId", "Path", "Width", "Blurhash" FROM "BaseItemImageInfos""#,
                3,
            ),
        ] {
            let rows = sorted_rows(&db, select).await;
            assert_eq!(rows.len(), count, "{select}");
            tables.push(rows);
        }
        tables
    })
    .await;
}

/// The ids of a series' picks, its specials last.
fn picks(result: &NextUpEpisodeBatchResult) -> Vec<Option<String>> {
    let id = |episode: &NextUpEpisode| episode.id.clone();
    [
        &result.last_watched,
        &result.next_up,
        &result.last_watched_for_rewatching,
        &result.next_played_for_rewatching,
    ]
    .map(|pick| pick.as_ref().map(id))
    .into_iter()
    .chain(result.specials.iter().map(|special| Some(id(special))))
    .collect()
}

#[tokio::test]
async fn next_up_comes_in_one_order() {
    assert_same(async |db| {
        let user = user(&db).await;
        let mut items = Vec::new();
        let mut watched = Vec::new();
        for n in 0..6_u128 {
            // Three libraries; the ids fall as the names rise.
            let first = 0x9000 - n * 0x100;
            let name = format!("Show {n}");
            let show = item(first, BaseItemKind::Series, &name, library(n % 3), 0);
            // Every number twice, the higher id first in every other series.
            for (slot, (season, number)) in
                (1..).zip([(1, 2), (1, 1), (0, 1), (2, 1), (1, 3), (0, 0)])
            {
                for copy in [n % 2, 1 - n % 2] {
                    let episode = episode(first + 0x10 * slot + copy, &show, season, number);
                    if season == 1 && number < 3 {
                        let played = match n {
                            // Two series last watched at one instant, one long
                            // ago, one an episode at a time.
                            1 | 2 => Some(hour(0)),
                            3 => Some(hour(-24 * 900)),
                            4 => Some(hour(number)),
                            _ => None,
                        };
                        watched.extend(played.map(|played| (episode.id.clone(), played)));
                    }
                    items.push(episode);
                }
            }
            items.push(show);
        }
        save(&db, &items).await;
        edit_some(&db, &items).await;
        for (episode, played) in watched {
            user_data(&db, &user, &episode, Some(played)).await;
        }

        let next_up = FerrofinNextUpService::new(db.clone());
        // The server names the libraries for the keys, and not for the episodes.
        let episodes = InternalItemsQuery {
            user: Some(user),
            ..InternalItemsQuery::default()
        };
        let series = InternalItemsQuery {
            top_parent_ids: [0, 1, 2].map(library).to_vec(),
            ..episodes.clone()
        };
        let mut answers = Vec::new();
        for (cutoff, count) in [(hour(-24 * 365), 3), (hour(-24 * 1000), 4)] {
            let keys = next_up.get_next_up_series_keys(&series, cutoff).await;
            let keys = keys.expect("keys");
            assert_eq!(keys.len(), count);
            for keys in [&keys[..], &keys[..1]] {
                let batch = next_up
                    .get_next_up_episodes_batch(&episodes, keys, true, true)
                    .await
                    .expect("batch");
                for key in keys {
                    answers.push((key.clone(), picks(&batch[key])));
                }
            }
        }
        answers
    })
    .await;
}

#[tokio::test]
async fn latest_comes_in_one_order() {
    assert_same(async |db| {
        let user = user(&db).await;
        let mut items = Vec::new();
        // All of a scan is added at one moment, but every fourth thing.
        for n in (0..24_u128).map(|n| (n * 7) % 24) {
            let added = i64::from(n % 4 == 0);
            let name = format!("Name {:02}", (n * 5) % 24);
            let new = |first, kind, top| item(first + n * 0x10, kind, &name, library(top), added);
            items.push(new(0x1000, BaseItemKind::Movie, 1));
            items.push(new(0x2000, BaseItemKind::MusicAlbum, 2));
            // One series in three shows an episode, one its season, one itself.
            let shown = n % 3;
            let show = new(0x3000, BaseItemKind::Series, 3);
            items.push(show.clone());
            for number in 1..=if shown == 1 { 2 } else { 1 } {
                items.push(BaseItemEntity {
                    series_id: Some(show.id.clone()),
                    ..new(0x4000 + number, BaseItemKind::Season, 3)
                });
            }
            for (slot, number) in [(1, 1), (2, 2)] {
                let old = shown == 0 && number == 2;
                items.push(BaseItemEntity {
                    season_id: Some(guid_to_db(id(0x4001 + n * 0x10))),
                    date_created: Some(hour(if old { -24 * 900 } else { added })),
                    ..episode(0x3000 + n * 0x10 + slot, &show, 1, number)
                });
            }
        }
        save(&db, &items).await;
        edit_some(&db, &items).await;

        let repository = repository(&db);
        let mut answers = Vec::new();
        for (kind, top, media_types) in [
            (CollectionType::movies, 1, vec![MediaType::Video]),
            (CollectionType::music, 2, Vec::new()),
            (CollectionType::tvshows, 3, vec![MediaType::Video]),
        ] {
            for limit in [4, 10, 100] {
                let query = InternalItemsQuery {
                    user: Some(Arc::clone(&user)),
                    top_parent_ids: vec![library(top)],
                    media_types: media_types.clone(),
                    is_played: Some(false),
                    is_virtual_item: Some(false),
                    limit: Some(limit),
                    ..InternalItemsQuery::default()
                };
                let rows = repository.get_latest_item_list(&query, kind).await;
                let rows = rows.expect("latest");
                let count = usize::try_from(limit.min(24)).expect("a count");
                assert_eq!(rows.len(), count, "{kind:?}");
                let cards: HashSet<&str> = rows.iter().map(|row| row.type_.as_str()).collect();
                let shows = kind == CollectionType::tvshows;
                assert_eq!(cards.len(), if shows { 3 } else { 1 }, "{cards:?}");
                answers.push(rows.into_iter().map(|row| row.id).collect::<Vec<_>>());
            }
        }
        answers
    })
    .await;
}

#[tokio::test]
async fn similar_items_with_one_score_come_in_one_order() {
    assert_same(async |db| {
        let films: Vec<BaseItemEntity> = (0..20_u128)
            .map(|n| 0x1000 + (n * 7) % 20)
            .map(|n| item(n, BaseItemKind::Movie, &format!("Film {n}"), library(1), 0))
            .collect();
        save(&db, &films).await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        for film in &films {
            let genre = (i32::from(ItemValueType::Genre), "Drama".to_owned());
            let film = Uuid::parse_str(&film.id).expect("an id");
            let saved = store.save_item_values(film, &[genre]).await;
            saved.expect("genre");
        }
        edit_some(&db, &films).await;

        let similar = FerrofinSimilarItemsManager::new(db.clone(), Arc::new(repository(&db)));
        let mut answers = Vec::new();
        for (limit, count) in [(5, 5), (50, 19)] {
            let options = DtoOptions::default();
            let rows = similar
                .get_similar_items(id(0x1005), &[], None, &options, Some(limit))
                .await
                .expect("similar")
                .expect("the film");
            assert_eq!(rows.len(), count);
            answers.push(rows.into_iter().map(|row| row.id).collect::<Vec<_>>());
        }
        answers
    })
    .await;
}

/// What the searches of [`a_search_finds_the_same_in_one_order`] find in `db`: the
/// candidates of a client's search, best first, and a browse by the same term.
async fn searches(db: &Database) -> Vec<(&'static str, Vec<Uuid>, Vec<Uuid>)> {
    let repository = repository(db);
    let mut found = Vec::new();
    for term in [
        "a",
        "Z",
        "é",
        "%",
        "_",
        r"\",
        "zo",
        "l'",
        "東京",
        "東京物",
        "кино",
        "élodie",
        "ELODIE",
        "istan",
        "İstan",
        "ISTANBUL",
        "ıst",
        "straß",
        "strass",
        "100%",
        "0% w",
        "r_s",
        r"k\sl",
        "spiderman",
        "spider-man",
        "the ab",
        "a b",
        "ab c",
        "ann lee",
        "filler 12",
        "!!",
        "is in no title",
    ] {
        let candidates = repository
            .search_provider_candidates(
                &SearchProviderQuery {
                    search_term: term.to_owned(),
                    ..SearchProviderQuery::default()
                },
                None,
            )
            .await
            .expect("candidates");
        let browsed = repository
            .get_item_list(&InternalItemsQuery {
                search_term: Some(term.to_owned()),
                order_by: vec![(ItemSortBy::SortName, SortOrder::Descending)],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("items");
        found.push((
            term,
            candidates
                .results
                .iter()
                .map(|found| found.item_id)
                .collect(),
            browsed
                .iter()
                .map(|item| Uuid::parse_str(&item.id).expect("an id"))
                .collect(),
        ));
    }
    found
}

/// With the index that PostgreSQL finds a term by, and without it, whatever the term:
/// short, with accents, in another script, with a `LIKE` wildcard or in no title. In a
/// Turkish database the index would miss some, and there is none where it does.
#[rstest]
#[case::english("en-US")]
#[case::turkish("tr-TR")]
#[tokio::test]
async fn a_search_finds_the_same_in_one_order(#[case] locale: &str) {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let names = [
        "Zoë Ash",
        "Amélie",
        "Élodie",
        "Elodie",
        "İstanbul",
        "Istanbul",
        "BAD ISTANBUL",
        "ıstanbul",
        "Straße",
        "STRASSE",
        "100% Wolf",
        "100 Wolf",
        "Under_score",
        "Under-score",
        r"Back\slash",
        "Spider-Man: Brand New Day",
        "L'Île aux chiens",
        "The Ab",
        "A B C",
        "ANN LEE",
        "東京物語",
        "Кино",
    ];
    let mut items = Vec::new();
    for (n, name) in (1..).zip(names) {
        // A person's sort name keeps its capitals.
        for (kind, n) in [(BaseItemKind::Movie, n), (BaseItemKind::Person, 1000 + n)] {
            items.push(BaseItemEntity {
                clean_name: Some(get_clean_value(name)),
                sort_name: Some(sort_name_for(kind, name)),
                ..item(n, kind, name, library(1), 0)
            });
        }
        items.push(BaseItemEntity {
            original_title: Some(name.to_owned()),
            ..item(2000 + n, BaseItemKind::Movie, "Translated", library(1), 0)
        });
    }
    for n in 0..600 {
        let name = format!("Filler {n}");
        items.push(BaseItemEntity {
            clean_name: Some(get_clean_value(&name)),
            ..item(3000 + n, BaseItemKind::Movie, &name, library(1), 0)
        });
    }

    let sqlite = sqlite_test_db().await;
    save(&sqlite, &items).await;
    let expected = searches(&sqlite).await;
    let database = server
        .create(&format!(
            "TEMPLATE template0 ENCODING 'UTF8' LOCALE 'C' LOCALE_PROVIDER icu ICU_LOCALE '{locale}'"
        ))
        .await;
    let db = database.open().await;
    db.run_migrations().await.expect("migrate");
    save(&db, &items).await;
    assert_eq!(searches(&db).await, expected, "without the index");

    db.build_search_index().await.expect("the index");
    db.close().await;
    database
        .execute(
            "ANALYZE;
             DO $$ BEGIN
                 EXECUTE format('ALTER DATABASE %I SET enable_seqscan = off', current_database());
                 EXECUTE format('ALTER DATABASE %I SET enable_indexscan = off', current_database());
             END $$",
        )
        .await;
    let db = database.open().await;
    assert_eq!(searches(&db).await, expected, "with the index");
    db.close().await;
    if locale == "tr-TR" {
        return;
    }
    // Fifteen is far fewer than all terms with three letters in a row need: it says that the
    // index was read at all, and the plan test in `translate_query.rs` says for which. The
    // sessions count their scans when they end.
    database
        .execute(
            "DO $$ BEGIN
                 FOR try IN 1..100 LOOP
                     PERFORM pg_stat_clear_snapshot();
                     IF (SELECT idx_scan >= 15 FROM pg_stat_user_indexes
                         WHERE indexrelname = 'FerrofinIX_BaseItems_Search_Trigram') THEN
                         RETURN;
                     END IF;
                     PERFORM pg_sleep(0.1);
                 END LOOP;
                 RAISE 'the searches did not read the index';
             END $$",
        )
        .await;
}
