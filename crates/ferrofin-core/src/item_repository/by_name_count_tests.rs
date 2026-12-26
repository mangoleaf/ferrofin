//! The series carrying a by-name page's values (upstream's `taggedSeries`)
//! are read from each series' own map rows ([`tagged_series_statement`]), and
//! only for the values the raw counts found on a series. Before gl-2157 the
//! statement read the page's values and paired each with every series.
//!
//! The reference here is that statement as it ran before: the new one, given
//! only the values the raw counts found on a series, returns the same rows
//! under the scopes of [`filters`]. Both push the same content scope
//! ([`push_content_scope`]), which names only the content row.

use super::*;
use crate::item_persistence_service::FerrofinItemPersistenceService;
use crate::latest_tv_repository::explain;
use crate::test_support::{
    fetch_item, seed_item_of_series, seed_item_value, seed_named_item, test_db,
};
use ferrofin_traits::persistence::ItemPersistenceService as _;

const LIBRARY: Uuid = Uuid::from_u128(0x2157_0001);
const OTHER_LIBRARY: Uuid = Uuid::from_u128(0x2157_0002);
const SERIES_TWO_NAMES: Uuid = Uuid::from_u128(0x2157_0010);
const SERIES_TWO_SPELLINGS: Uuid = Uuid::from_u128(0x2157_0011);
const SERIES_ELSEWHERE: Uuid = Uuid::from_u128(0x2157_0012);
const SERIES_UNTAGGED: Uuid = Uuid::from_u128(0x2157_0013);
const MOVIE: Uuid = Uuid::from_u128(0x2157_0020);
const SONG: Uuid = Uuid::from_u128(0x2157_0021);

/// Before gl-2157: `taggedSeries`, the raw counts' join restricted to series.
fn tagged_series_statement_before(
    scope: &ByNameScope<'_>,
    clean_names: &[String],
) -> QueryBuilder<'static> {
    let mut qb = QueryBuilder::new(r#"SELECT iv."CleanValue", ci."Id" FROM "#);
    push_value_links(&mut qb, scope, clean_names);
    qb.push(r#" AND ci."Type" = "#)
        .push_bind(stored_type_name(BaseItemKind::Series).unwrap_or_default());
    push_content_scope(&mut qb, scope, InnerScope::Counts);
    qb
}

/// Episode `n` of `series`.
fn episode(series: Uuid, n: u128) -> Uuid {
    Uuid::from_u128((series.as_u128() << 8) | n)
}

/// Moves `ids` into `library`, through the real upsert.
async fn set_top_parent(db: &Database, library: Uuid, ids: &[Uuid]) {
    let mut rows = Vec::with_capacity(ids.len());
    for id in ids {
        let mut row = fetch_item(db, *id).await;
        row.top_parent_id = Some(guid_to_db(library));
        rows.push(row);
    }
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&rows)
        .await
        .expect("set top parent");
}

/// Two libraries of series, episodes, a movie and a song carrying genres: a
/// series with two genres, a series whose genre is written twice (two
/// spellings of one clean name) with an episode tagged itself, a series in the
/// other library, an untagged series with a tagged episode, two episodes per
/// series, and a genre only the movie carries.
async fn seeded() -> Database {
    let db = test_db().await;
    let mut in_library = Vec::new();
    for (series, name) in [
        (SERIES_TWO_NAMES, "Two Names"),
        (SERIES_TWO_SPELLINGS, "Two Spellings"),
        (SERIES_ELSEWHERE, "Elsewhere"),
        (SERIES_UNTAGGED, "Untagged"),
    ] {
        seed_named_item(&db, series, BaseItemKind::Series, name).await;
        for n in 0..2u128 {
            let id = episode(series, n);
            seed_item_of_series(&db, id, BaseItemKind::Episode, "Episode", series).await;
            if series != SERIES_ELSEWHERE {
                in_library.push(id);
            }
        }
        if series != SERIES_ELSEWHERE {
            in_library.push(series);
        }
    }
    seed_item_value(&db, SERIES_TWO_NAMES, ItemValueType::Genre, "Drama").await;
    seed_item_value(&db, SERIES_TWO_NAMES, ItemValueType::Genre, "Comedy").await;
    seed_item_value(&db, SERIES_TWO_SPELLINGS, ItemValueType::Genre, "Drama").await;
    seed_item_value(&db, SERIES_TWO_SPELLINGS, ItemValueType::Genre, "DRAMA").await;
    let tagged_episode = episode(SERIES_TWO_SPELLINGS, 0);
    seed_item_value(&db, tagged_episode, ItemValueType::Genre, "Drama").await;
    seed_item_value(&db, SERIES_ELSEWHERE, ItemValueType::Genre, "Drama").await;
    let stray = episode(SERIES_UNTAGGED, 0);
    seed_item_value(&db, stray, ItemValueType::Genre, "Comedy").await;
    seed_named_item(&db, MOVIE, BaseItemKind::Movie, "Movie").await;
    seed_item_value(&db, MOVIE, ItemValueType::Genre, "Drama").await;
    seed_item_value(&db, MOVIE, ItemValueType::Genre, "Western").await;
    seed_named_item(&db, SONG, BaseItemKind::Audio, "Song").await;
    seed_item_value(&db, SONG, ItemValueType::Genre, "Comedy").await;
    in_library.push(MOVIE);
    set_top_parent(&db, LIBRARY, &in_library).await;
    let elsewhere: Vec<Uuid> = [SERIES_ELSEWHERE, SONG]
        .into_iter()
        .chain((0..2u128).map(|n| episode(SERIES_ELSEWHERE, n)))
        .collect();
    set_top_parent(&db, OTHER_LIBRARY, &elsewhere).await;
    db
}

/// The scopes compared: none, one library, kinds excluded, a series excluded
/// by id, and a library with a kind excluded.
fn filters() -> Vec<(InternalItemsQuery, Vec<String>, Vec<String>)> {
    let library = to_guid_strings(&[LIBRARY]);
    let movie = vec![
        stored_type_name(BaseItemKind::Movie)
            .expect("stored")
            .to_owned(),
    ];
    let episode = vec![
        stored_type_name(BaseItemKind::Episode)
            .expect("stored")
            .to_owned(),
    ];
    let excluding_series = InternalItemsQuery {
        exclude_item_ids: vec![SERIES_TWO_NAMES],
        ..InternalItemsQuery::default()
    };
    vec![
        (InternalItemsQuery::default(), Vec::new(), Vec::new()),
        (InternalItemsQuery::default(), library.clone(), Vec::new()),
        (InternalItemsQuery::default(), Vec::new(), movie),
        (excluding_series, Vec::new(), Vec::new()),
        (InternalItemsQuery::default(), library, episode),
    ]
}

/// Given the values the raw counts found on a series, the statement returns
/// the rows the statement before gl-2157 returned for every value of the page,
/// under each scope of [`filters`]: one per series and value row, so a series
/// carrying two spellings of a value is there twice, as before.
#[tokio::test]
async fn tagged_series_statement_matches_the_statement_before() {
    let db = seeded().await;
    // "Drama" and "DRAMA" are one clean name; no series carries "western".
    let clean_names = vec![
        "comedy".to_owned(),
        "drama".to_owned(),
        "western".to_owned(),
    ];
    let series_type = stored_type_name(BaseItemKind::Series).expect("stored");
    let type_ints = [i64::from(i32::from(ItemValueType::Genre))];
    let scopes = filters();
    let mut nonempty = 0;
    for (filter, top_parents, exclude_type_names) in &scopes {
        let scope = ByNameScope {
            filter,
            type_ints: &type_ints,
            content_type_names: None,
            exclude_type_names,
            media_types: &[],
            ancestors: &[],
            top_parents,
            libraries: ScopedLibraries::Other,
        };
        let raw_counts: Vec<(String, String, Option<String>, i64)> =
            raw_counts_statement(&scope, &clean_names)
                .build_query_as()
                .fetch_all(db.pool())
                .await
                .expect("raw counts");
        let mut series_names: Vec<String> = raw_counts
            .into_iter()
            .filter(|(_, ty, _, _)| ty == series_type)
            .map(|(name, _, _, _)| name)
            .collect();
        series_names.sort_unstable();
        series_names.dedup();
        assert!(
            !series_names.contains(&"western".to_owned()),
            "{series_names:?}"
        );
        let mut before: Vec<(String, String)> =
            tagged_series_statement_before(&scope, &clean_names)
                .build_query_as()
                .fetch_all(db.pool())
                .await
                .expect("tagged series before");
        let mut after: Vec<(String, String)> = if series_names.is_empty() {
            Vec::new()
        } else {
            tagged_series_statement(&scope, &series_names)
                .build_query_as()
                .fetch_all(db.pool())
                .await
                .expect("tagged series")
        };
        before.sort_unstable();
        after.sort_unstable();
        assert_eq!(
            after, before,
            "{filter:?} {top_parents:?} {exclude_type_names:?}"
        );
        nonempty += usize::from(!before.is_empty());
    }
    assert_eq!(nonempty, scopes.len(), "every scope keeps a tagged series");
}

/// Plan pin for [`tagged_series_statement`]: the series first, by a
/// `Type`-led index (by primary key when the scope lists item ids), the scope
/// on each, then its own map rows by `IX_ItemValuesMap_ItemId` and each value
/// by its primary key, under the scopes of [`filters`] and a listing of item
/// ids, each with and without an ancestor scope, with no table scanned. Before
/// gl-2157 the statement paired every page value with every series and probed
/// the map per pair (`ItemValueId=? AND ItemId=?`).
#[tokio::test]
async fn tagged_series_statement_walks_series_then_their_map_rows() {
    let db = test_db().await;
    let clean_names = vec!["drama".to_owned(), "comedy".to_owned()];
    let type_ints = [i64::from(i32::from(ItemValueType::Studios))];
    let ancestors = to_guid_strings(&[LIBRARY]);
    let listing = InternalItemsQuery {
        item_ids: vec![SERIES_TWO_NAMES],
        ..InternalItemsQuery::default()
    };
    let mut scopes = filters();
    scopes.push((listing, Vec::new(), Vec::new()));
    for (n, (filter, top_parents, exclude_type_names)) in scopes.iter().enumerate() {
        for ancestors in [&[][..], &ancestors[..]] {
            let scope = ByNameScope {
                filter,
                type_ints: &type_ints,
                content_type_names: None,
                exclude_type_names,
                media_types: &[],
                ancestors,
                top_parents,
                libraries: ScopedLibraries::Other,
            };
            let plan: Vec<String> = explain(&db, tagged_series_statement(&scope, &clean_names))
                .await
                .split(" | ")
                .map(str::to_owned)
                .collect();
            let at = |row: &str| {
                plan.iter()
                    .position(|d| d == row)
                    .unwrap_or_else(|| panic!("no {row}: {plan:#?}"))
            };
            let ci = if filter.item_ids.is_empty() {
                plan.iter().position(|d| {
                    d.starts_with("SEARCH ci USING INDEX IX_BaseItems_Type_")
                        && d.ends_with("(Type=?)")
                })
            } else {
                plan.iter()
                    .position(|d| d == "SEARCH ci USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)")
            }
            .unwrap_or_else(|| panic!("scope {n}: no series search: {plan:#?}"));
            let ivm = at("SEARCH ivm USING INDEX IX_ItemValuesMap_ItemId (ItemId=?)");
            let iv = at("SEARCH iv USING INDEX sqlite_autoindex_ItemValues_1 (ItemValueId=?)");
            assert!(ci < ivm && ivm < iv, "scope {n}: {plan:#?}");
            assert!(
                !plan.iter().any(|d| d.starts_with("SCAN ")),
                "scope {n}: {plan:#?}"
            );
        }
    }
}
