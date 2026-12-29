//! Listings whose scope names few items (a series', a season's, an album's or an artist's own)
//! read those by id on SQLite, not every item of their kind on the server (gl-2144).

use super::*;
use crate::latest_tv_repository::explain;
use crate::test_support::{
    fetch_item, item_repository_over, save_item, seed_item_value, seed_music_artist_item,
    seed_top_parented_item, seed_user_with_defaults, test_db,
};
use crate::translate_query::build_query;
use ferrofin_db::sql::Backend;
use ferrofin_model::data::MediaType;
use ferrofin_model::dto::SortOrder;
use ferrofin_model::live_tv::ItemSortBy;
use ferrofin_traits::persistence::ItemPersistenceService as _;

const SCOPE: Uuid = Uuid::from_u128(0x2144_0001);
const LIBRARY: Uuid = Uuid::from_u128(0x2144_0002);
const OTHER_LIBRARY: Uuid = Uuid::from_u128(0x2144_0003);
const USER: Uuid = Uuid::from_u128(0x2144_0009);

fn below(kind: BaseItemKind) -> InternalItemsQuery {
    let mut query = InternalItemsQuery {
        recursive: true,
        ..InternalItemsQuery::default()
    };
    query.set_parent(Some((SCOPE, kind)));
    query
}

/// The three ways to ask for an artist's items.
fn credited() -> [InternalItemsQuery; 3] {
    let of = InternalItemsQuery::default;
    [
        InternalItemsQuery {
            artist_ids: vec![SCOPE],
            ..of()
        },
        InternalItemsQuery {
            album_artist_ids: vec![SCOPE],
            ..of()
        },
        InternalItemsQuery {
            contributing_artist_ids: vec![SCOPE],
            ..of()
        },
    ]
}

/// The first step of `plan` that reads `BaseItems` other than by id.
fn not_by_id(plan: &str) -> Option<&str> {
    let by_id = ["(Id=?)", " Id=?)", "(rowid=?)"];
    plan.split(" | ").find(|step| {
        (step.starts_with("SCAN bi") || step.starts_with("SEARCH bi"))
            && !by_id.iter().any(|key| step.ends_with(key))
    })
}

/// A plain listing of such a scope only reaches `BaseItems` by id, from the scope's own rows, for
/// its page and for its total: over the kinds, the libraries, and the filters and orders that have
/// an index of their own.
#[tokio::test]
async fn a_scopes_few_items_are_reached_by_id() {
    let db = test_db().await;
    let user = Arc::new(seed_user_with_defaults(&db, USER).await);
    let of = InternalItemsQuery::default;
    let scopes = [
        BaseItemKind::Series,
        BaseItemKind::Season,
        BaseItemKind::MusicAlbum,
        BaseItemKind::MusicArtist,
    ]
    .map(below);
    let kinds = [
        vec![],
        vec![BaseItemKind::Audio],
        vec![BaseItemKind::Audio, BaseItemKind::Episode],
    ];
    let libraries = [vec![], vec![LIBRARY], vec![LIBRARY, OTHER_LIBRARY]];
    let filters = [
        of(),
        InternalItemsQuery {
            is_folder: Some(false),
            media_types: vec![MediaType::Audio, MediaType::Video],
            ..of()
        },
        InternalItemsQuery {
            is_virtual_item: Some(false),
            media_types: vec![MediaType::Audio],
            ..of()
        },
        InternalItemsQuery {
            is_virtual_item: Some(false),
            is_played: Some(false),
            ..of()
        },
    ];
    let orders = [
        vec![],
        vec![(ItemSortBy::SortName, SortOrder::Ascending)],
        vec![(ItemSortBy::DateCreated, SortOrder::Descending)],
    ];
    let mut elsewhere = std::collections::BTreeMap::new();
    let given = InternalItemsQuery {
        ancestor_ids: vec![SCOPE],
        drive_from_parent_subtree: true,
        ..of()
    };
    for scope in scopes.into_iter().chain(credited()).chain([given.clone()]) {
        for kinds in &kinds {
            for libraries in &libraries {
                for filter in &filters {
                    // Ties come in the order of another index: tested per item.
                    let virtual_or_folder = filter.is_virtual_item.or(filter.is_folder);
                    if *kinds == [BaseItemKind::Audio] && virtual_or_folder.is_some() {
                        continue;
                    }
                    for order in &orders {
                        let query = InternalItemsQuery {
                            user: Some(Arc::clone(&user)),
                            include_item_types: kinds.clone(),
                            top_parent_ids: libraries.clone(),
                            is_folder: filter.is_folder,
                            is_virtual_item: filter.is_virtual_item,
                            is_played: filter.is_played,
                            media_types: filter.media_types.clone(),
                            order_by: order.clone(),
                            limit: Some(50),
                            ..scope.clone()
                        };
                        for shape in [QueryShape::FullRows, QueryShape::Count] {
                            let plan = explain(&db, build_query(&query, shape)).await;
                            if let Some(step) = not_by_id(&plan) {
                                elsewhere.insert(step.to_owned(), plan.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    // The questions the server itself asks of one folder, without a user.
    let of_the_folder = [
        InternalItemsQuery {
            include_owned_items: true,
            ..given.clone()
        },
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Episode],
            parent_index_number: Some(1),
            index_number: Some(1),
            is_virtual_item: Some(false),
            ..given
        },
    ];
    for query in &of_the_folder {
        let plan = explain(&db, build_query(query, QueryShape::IdsOnly)).await;
        if let Some(step) = not_by_id(&plan) {
            elsewhere.insert(step.to_owned(), plan.clone());
        }
    }
    assert!(elsewhere.is_empty(), "{elsewhere:#?}");
}

/// The listings that keep the test per item, since another filter may find a few rows where the
/// scope holds thousands, or since their ties come in the order of another index.
#[tokio::test]
async fn any_other_listing_is_tested_per_item() {
    let db = test_db().await;
    let user = Arc::new(seed_user_with_defaults(&db, USER).await);
    let of = InternalItemsQuery::default;
    let [artist, album_artist, _] = credited();
    for (what, query) in [
        ("a folder's items", below(BaseItemKind::Folder)),
        (
            "a series' own children",
            InternalItemsQuery {
                recursive: false,
                ..below(BaseItemKind::Series)
            },
        ),
        (
            "a genre's items",
            InternalItemsQuery {
                genre_ids: vec![SCOPE],
                ..of()
            },
        ),
        (
            "an artist's items below a folder",
            InternalItemsQuery {
                artist_ids: vec![SCOPE],
                ..below(BaseItemKind::Folder)
            },
        ),
        (
            "a compilation artist's albums",
            InternalItemsQuery {
                include_item_types: vec![BaseItemKind::MusicAlbum],
                ..album_artist
            },
        ),
    ] {
        assert!(!reads_the_scope(&user, &query), "{what}");
    }
    let filters = vec![
        InternalItemsQuery {
            is_favorite: Some(true),
            ..of()
        },
        InternalItemsQuery {
            is_resumable: Some(true),
            ..of()
        },
        InternalItemsQuery {
            is_locked: Some(true),
            ..of()
        },
        InternalItemsQuery {
            is_folder: Some(true),
            ..of()
        },
        InternalItemsQuery {
            is_missing: Some(true),
            ..of()
        },
        InternalItemsQuery {
            media_types: vec![MediaType::Audio, MediaType::Photo],
            ..of()
        },
        InternalItemsQuery {
            person_ids: vec![LIBRARY],
            ..of()
        },
        InternalItemsQuery {
            item_ids: vec![LIBRARY],
            ..of()
        },
    ];
    for scope in [below(BaseItemKind::Series), artist.clone()] {
        assert!(reads_the_scope(&user, &scope));
        for filter in &filters {
            let query = InternalItemsQuery {
                recursive: scope.recursive,
                parent_id: scope.parent_id,
                parent_type: scope.parent_type,
                artist_ids: scope.artist_ids.clone(),
                ..filter.clone()
            };
            assert!(!reads_the_scope(&user, &query), "{filter:?}");
        }
    }
    let songs = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Audio],
        ..artist
    };
    assert!(reads_the_scope(&user, &songs));
    let sql = statement(&songs);
    assert!(!drives(&sql), "without a user: {sql}");
}

/// Whether the statement starts from the ids its scope lists.
fn reads_the_scope(user: &Arc<UserEntity>, query: &InternalItemsQuery) -> bool {
    drives(&statement(&InternalItemsQuery {
        user: Some(Arc::clone(user)),
        ..query.clone()
    }))
}

fn statement(query: &InternalItemsQuery) -> String {
    let qb = build_query(query, QueryShape::IdsOnly);
    qb.build().into_parts().0.as_str().to_owned()
}

fn drives(sql: &str) -> bool {
    [r#""AncestorIds" a"#, r#""ItemValuesMap" ivm"#]
        .iter()
        .any(|list| {
            sql.contains(&format!(r#"bi."Id" IN (SELECT a."ItemId" FROM {list}"#))
                || sql.contains(&format!(r#"bi."Id" IN (SELECT ivm."ItemId" FROM {list}"#))
        })
}

/// An artist's songs that tie keep the order they had, whether or not a sort is asked for: by
/// library, then as stored (PostgreSQL: as stored). Listed with everything else, one row per
/// group, they tie by id.
#[tokio::test]
async fn an_artists_songs_that_tie_keep_their_order() {
    let db = test_db().await;
    let user = Arc::new(seed_user_with_defaults(&db, USER).await);
    seed_music_artist_item(&db, SCOPE, "Band").await;
    let [first, second, last] = [9, 3, 6].map(|n| Uuid::from_u128(0x2144_0010 + n));
    for (song, library) in [(first, OTHER_LIBRARY), (last, LIBRARY), (second, LIBRARY)] {
        seed_top_parented_item(&db, song, BaseItemKind::Audio, "Intro", library).await;
        seed_item_value(&db, song, ItemValueType::Artist, "Band").await;
    }
    let as_listed = match db.backend() {
        Backend::Sqlite => [last, second, first],
        Backend::Postgres => [first, last, second],
    };
    let by_name = vec![(ItemSortBy::SortName, SortOrder::Ascending)];
    for (kinds, want) in [
        (vec![BaseItemKind::Audio], as_listed),
        (vec![], [second, last, first]),
    ] {
        for order_by in [vec![], by_name.clone()] {
            let [songs, ..] = credited();
            let ids = item_repository_over(db.clone())
                .get_item_ids(&InternalItemsQuery {
                    user: Some(Arc::clone(&user)),
                    include_item_types: kinds.clone(),
                    top_parent_ids: vec![OTHER_LIBRARY, LIBRARY],
                    order_by: order_by.clone(),
                    ..songs
                })
                .await
                .expect("songs");
            assert_eq!(ids, want, "{kinds:?} by {order_by:?}");
        }
    }
}

/// Under these sorts and filters, songs that tie come as the test per item lists them. An
/// exclusion that matches nothing makes the statement do that.
#[tokio::test]
async fn songs_that_tie_keep_their_order_under_each_sort_and_filter() {
    type Filter = (&'static str, fn(&mut InternalItemsQuery));
    let db = test_db().await;
    let user = Arc::new(seed_user_with_defaults(&db, USER).await);
    seed_music_artist_item(&db, SCOPE, "Band").await;
    let persistence = crate::FerrofinItemPersistenceService::new(db.clone());
    // The keys (the ids), the dates and the track numbers each have an order of their own. Most
    // track numbers belong to two songs.
    for n in 0..7_u8 {
        let song = Uuid::from_u128(0x2144_0100 - u128::from(n));
        let library = if n % 2 == 0 { LIBRARY } else { OTHER_LIBRARY };
        seed_top_parented_item(&db, song, BaseItemKind::Audio, "Intro", library).await;
        seed_item_value(&db, song, ItemValueType::Artist, "Band").await;
        let mut row = fetch_item(&db, song).await;
        // A song's own sort name starts with its numbers, so that no two would tie.
        row.forced_sort_name = Some("Intro".to_owned());
        row.date_created =
            Some(chrono::DateTime::UNIX_EPOCH + chrono::Days::new(u64::from(n * 5 % 7)));
        row.parent_index_number = Some(1);
        row.index_number = Some(i64::from(n * 3 % 7 / 2));
        row.media_type = Some("Audio".to_owned());
        save_item(&db, &row).await;
        persistence
            .set_ancestors(song, &[SCOPE])
            .await
            .expect("ancestors");
    }
    let [by_artist, ..] = credited();
    let scopes = [
        (below(BaseItemKind::MusicAlbum), vec![], 7),
        (by_artist.clone(), vec![LIBRARY], 4),
        (by_artist, vec![LIBRARY, OTHER_LIBRARY], 7),
    ];
    let numbers = [ItemSortBy::ParentIndexNumber, ItemSortBy::IndexNumber];
    let orders = [
        vec![],
        vec![ItemSortBy::SortName],
        vec![ItemSortBy::Name],
        vec![ItemSortBy::Album],
        vec![ItemSortBy::StartDate],
        vec![ItemSortBy::IsFolder],
        numbers[..1].to_vec(),
        numbers.to_vec(),
    ];
    // The first three are read by id where the sort keeps the ties, the others never are.
    let filters: [Filter; 6] = [
        ("no filter", |_| {}),
        ("not played", |query| query.is_played = Some(false)),
        ("audio", |query| query.media_types = vec![MediaType::Audio]),
        ("files", |query| query.is_folder = Some(false)),
        ("not missing", |query| query.is_missing = Some(false)),
        ("not virtual", |query| query.is_virtual_item = Some(false)),
    ];
    for (scope, libraries, count) in scopes {
        for keys in &orders {
            for (name, narrow) in filters {
                let listed = async |exclude_item_ids: Vec<Uuid>| {
                    let mut query = InternalItemsQuery {
                        user: Some(Arc::clone(&user)),
                        include_item_types: vec![BaseItemKind::Audio],
                        top_parent_ids: libraries.clone(),
                        order_by: keys
                            .iter()
                            .map(|key| (*key, SortOrder::Ascending))
                            .collect(),
                        exclude_item_ids,
                        ..scope.clone()
                    };
                    narrow(&mut query);
                    item_repository_over(db.clone())
                        .get_item_ids(&query)
                        .await
                        .expect("songs")
                };
                let songs = listed(vec![]).await;
                assert_eq!(songs.len(), count);
                assert_eq!(
                    songs,
                    listed(vec![USER]).await,
                    "by {keys:?} in {libraries:?}, {name}"
                );
            }
        }
    }
}

/// Episodes below a folder that tie on the numbers and the sort name come, read by id, in the
/// order the test per item lists them: by series key and season number, then as stored.
#[tokio::test]
async fn episodes_below_a_folder_that_tie_keep_their_order() {
    let db = test_db().await;
    let persistence = crate::FerrofinItemPersistenceService::new(db.clone());
    seed_top_parented_item(&db, SCOPE, BaseItemKind::Season, "Season 1", LIBRARY).await;
    // Stored in this order. The ids, the seasons and the keys each have another.
    let [season_two, first, second, other_key] =
        [1, 9, 3, 6].map(|n| Uuid::from_u128(0x2242_0010 + n));
    for (episode, season, key) in [
        (season_two, 2, "b"),
        (first, 1, "b"),
        (second, 1, "b"),
        (other_key, 1, "a"),
    ] {
        seed_top_parented_item(&db, episode, BaseItemKind::Episode, "Pilot", LIBRARY).await;
        let mut row = fetch_item(&db, episode).await;
        row.forced_sort_name = Some("Pilot".to_owned());
        row.parent_index_number = Some(season);
        row.index_number = Some(1);
        row.series_presentation_unique_key = Some(key.to_owned());
        save_item(&db, &row).await;
        persistence
            .set_ancestors(episode, &[SCOPE])
            .await
            .expect("ancestors");
    }
    let by_season = vec![
        (ItemSortBy::ParentIndexNumber, SortOrder::Descending),
        (ItemSortBy::IndexNumber, SortOrder::Ascending),
    ];
    let by_number = by_season[1..].to_vec();
    for (order_by, limit, want) in [
        (by_season, None, vec![season_two, other_key, first, second]),
        (
            by_number.clone(),
            None,
            vec![other_key, first, second, season_two],
        ),
        (by_number, Some(1), vec![other_key]),
    ] {
        for drive_from_parent_subtree in [true, false] {
            // PostgreSQL gives the ties of the test per item no order.
            if !drive_from_parent_subtree && db.backend() == Backend::Postgres {
                continue;
            }
            let rows = item_repository_over(db.clone())
                .get_item_list(&InternalItemsQuery {
                    include_item_types: vec![BaseItemKind::Episode],
                    ancestor_ids: vec![SCOPE],
                    recursive: true,
                    order_by: order_by.clone(),
                    limit,
                    drive_from_parent_subtree,
                    ..InternalItemsQuery::default()
                })
                .await
                .expect("episodes");
            let ids: Vec<Uuid> = rows
                .iter()
                .map(|row| Uuid::parse_str(&row.id).expect("id"))
                .collect();
            assert_eq!(
                ids, want,
                "by {order_by:?}, by id: {drive_from_parent_subtree}"
            );
        }
    }
}
