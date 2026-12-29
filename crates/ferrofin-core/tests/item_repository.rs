//! Integration tests for the unit-1 item repository, persistence, and counts.
//!
//! Each test spins up an in-memory `ferrofin-db` database (migrations applied),
//! persists rows through [`FerrofinItemPersistenceService`], then queries them back
//! through [`FerrofinItemRepository`] / [`FerrofinItemCountService`] to exercise the
//! `InternalItemsQuery` → SQL translation end to end.

mod sql_statements;

use std::sync::Arc;

use ferrofin_core::item_type_lookup::ItemTypeLookup;
use ferrofin_core::video_versions::{DbVersionReader, VersionRowReader as _};
use ferrofin_core::{
    FerrofinItemCountService, FerrofinItemPersistenceService, FerrofinItemRepository,
};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql::{self, QueryBuilder};
use ferrofin_db::test_support::{is_sqlite, test_db};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::SortOrder;
use ferrofin_model::live_tv::ItemSortBy;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::{
    ItemCountService, ItemPersistenceService, ItemRepository, ItemTypeLookup as _,
};
use uuid::Uuid;

/// The stored `Type` name for a kind (as the fixtures set it).
fn type_name(kind: BaseItemKind) -> String {
    ItemTypeLookup::new()
        .base_item_kind_names()
        .get(&kind)
        .cloned()
        .unwrap_or_default()
}

/// Builds a minimal item row of the given kind with a name.
fn item(id: Uuid, kind: BaseItemKind, name: &str) -> BaseItemEntity {
    BaseItemEntity {
        id: id.to_string(),
        album: None,
        album_artists: None,
        artists: None,
        audio: None,
        channel_id: None,
        clean_name: Some(name.to_lowercase()),
        community_rating: None,
        critic_rating: None,
        custom_rating: None,
        data: None,
        date_created: Some(chrono::Utc::now()),
        date_last_media_added: None,
        date_last_refreshed: None,
        date_last_saved: None,
        date_modified: None,
        end_date: None,
        episode_title: None,
        external_id: None,
        external_series_id: None,
        external_service_id: None,
        extra_type: None,
        forced_sort_name: None,
        genres: None,
        height: None,
        index_number: None,
        inherited_parental_rating_sub_value: None,
        inherited_parental_rating_value: None,
        is_folder: false,
        is_in_mixed_folder: false,
        is_locked: false,
        is_movie: kind == BaseItemKind::Movie,
        is_repeat: false,
        is_series: kind == BaseItemKind::Series,
        is_virtual_item: false,
        lufs: None,
        media_type: None,
        name: Some(name.to_owned()),
        normalization_gain: None,
        official_rating: None,
        original_title: None,
        original_language: None,
        overview: None,
        owner_id: None,
        parent_id: None,
        parent_index_number: None,
        path: None,
        preferred_metadata_country_code: None,
        preferred_metadata_language: None,
        premiere_date: None,
        presentation_unique_key: None,
        primary_version_id: None,
        production_locations: None,
        production_year: None,
        run_time_ticks: None,
        season_id: None,
        season_name: None,
        series_id: None,
        series_name: None,
        series_presentation_unique_key: None,
        show_id: None,
        size: None,
        sort_name: Some(name.to_owned()),
        start_date: None,
        studios: None,
        tagline: None,
        tags: None,
        top_parent_id: None,
        total_bitrate: None,
        type_: type_name(kind),
        unrated_type: None,
        width: None,
    }
}

/// SQLite only: for the tests that read `EXPLAIN QUERY PLAN`.
async fn sqlite_db() -> Database {
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrate");
    db
}

fn repo(db: &Database) -> FerrofinItemRepository {
    FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()))
}

/// `EXPLAIN QUERY PLAN` for `sql`, flattened to one line.
async fn plan(db: &Database, sql: &str) -> String {
    use sqlx::Row as _;

    sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
        .fetch_all(db.sqlite_pool().expect("SQLite"))
        .await
        .expect("explain")
        .iter()
        .map(|r| r.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Today's full-row page: the ids statement, which neither the movie keys
/// page nor the ungrouped keys page changes, with the full-row projection.
/// This keeps the oracle's predicates, grouping, ordering and binds identical.
async fn full_row_page(db: &Database, filter: &InternalItemsQuery) -> Vec<BaseItemEntity> {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let (sql, args) = build_query(filter, QueryShape::IdsOnly)
        .build()
        .into_parts();
    let sql = sql
        .as_str()
        .replacen(r#"SELECT bi."Id" FROM"#, "SELECT bi.* FROM", 1);
    QueryBuilder::with_arguments(sql, args)
        .build_query_as()
        .fetch_all(db.pool())
        .await
        .expect("full-row page")
}

async fn movie_page_fixture() -> (Database, InternalItemsQuery) {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xB00)).await;
    let library = Uuid::from_u128(0xB01);
    let other_library = Uuid::from_u128(0xB02);
    let mut rows = vec![
        item(library, BaseItemKind::CollectionFolder, "Movies"),
        item(other_library, BaseItemKind::CollectionFolder, "Other"),
    ];
    // Insert in reverse ID order. Equal names, years and NULL sort keys must
    // keep the original sort's tie order, even at a page boundary.
    for n in (1_u128..=24).rev() {
        let mut row = item(Uuid::from_u128(0xC00 + n), BaseItemKind::Movie, "Same");
        row.sort_name = (n > 4).then(|| "same".to_owned());
        row.production_year = (n % 3 != 0).then_some(if n % 2 == 0 { 2000 } else { 2001 });
        if n % 5 == 0 {
            row.name = Some("Another name with the same sort key".to_owned());
        }
        row.presentation_unique_key = Some(format!("movie-{n}"));
        row.top_parent_id = Some(library.to_string().to_uppercase());
        row.overview = Some(format!("Full payload for {n}: {}", "x".repeat(4096)));
        if n == 24 {
            row.top_parent_id = Some(other_library.to_string().to_uppercase());
        }
        rows.push(row);
    }
    // A primary and alternate share a key. The default browse hides the
    // alternate behind its same-library primary. With owned items explicitly
    // included, a year filter can leave only the alternate eligible, exercising
    // filtering before representative selection.
    let mut alternate = rows.last().expect("movie 1").clone();
    alternate.id = Uuid::from_u128(0xD00).to_string();
    alternate.primary_version_id = Some(Uuid::from_u128(0xC01).to_string().to_uppercase());
    alternate.production_year = Some(1999);
    rows.push(alternate);
    for row in &mut rows {
        row.id = row.id.to_uppercase();
    }
    persist.save_items(&rows).await.expect("save");
    // The writer fills missing sort names; reproduce nullable adopted rows
    // explicitly so the regression exercises SQL's NULL ordering too.
    sql::query(r#"UPDATE "BaseItems" SET "SortName" = NULL WHERE "Id" <= ? AND "Type" = ?"#)
        .bind(Uuid::from_u128(0xC04).to_string().to_uppercase())
        .bind(type_name(BaseItemKind::Movie))
        .execute(db.writer())
        .await
        .expect("nullable sort keys");

    let base = InternalItemsQuery {
        user: Some(Arc::new(user)),
        recursive: true,
        top_parent_ids: vec![library],
        include_item_types: vec![BaseItemKind::Movie],
        order_by: vec![
            (ItemSortBy::SortName, SortOrder::Ascending),
            (ItemSortBy::ProductionYear, SortOrder::Ascending),
        ],
        enable_total_record_count: true,
        ..Default::default()
    };
    (db, base)
}

/// A movie page and its total are one statement: the page carries the count
/// of the groups it was cut from, so `get_items` sends no count statement.
#[tokio::test]
async fn a_movie_page_and_its_total_are_one_statement() {
    sql_statements::record_statements();
    let (db, base) = movie_page_fixture().await;
    let repository = repo(&db);
    let filter = InternalItemsQuery {
        limit: Some(5),
        start_index: Some(5),
        ..base
    };
    let (page, statements) = sql_statements::statements_of(repository.get_items(&filter)).await;
    let page = page.expect("page");
    assert_eq!((page.items.len(), page.total_record_count), (5, 23));
    if is_sqlite(&db) {
        assert_eq!(
            statements
                .iter()
                .filter(|statement| statement.contains("movie_reps"))
                .count(),
            1,
            "{statements:#?}"
        );
        assert!(
            !statements
                .iter()
                .any(|statement| statement.trim_start().starts_with("SELECT COUNT(*)")),
            "no count statement: {statements:#?}"
        );
    }
}

#[tokio::test]
async fn movie_page_hydration_preserves_versions_filters_ties_and_totals() {
    let (db, base) = movie_page_fixture().await;
    let repository = repo(&db);
    for (years, include_owned_items) in [
        (vec![], false),
        (vec![], true),
        (vec![1999], false),
        (vec![1999], true),
        (vec![2000], false),
        (vec![2099], false),
    ] {
        let unpaged = InternalItemsQuery {
            years,
            include_owned_items,
            ..base.clone()
        };
        let all = full_row_page(&db, &unpaged).await;
        if unpaged.years.is_empty() {
            assert_eq!(
                all.len(),
                23,
                "collapse alternate and exclude other library"
            );
            assert!(!all.iter().any(|row| row.primary_version_id.is_some()));
        } else if unpaged.years == [1999] {
            // Filtering out the primary by year does not make its alternate
            // visible under the 12.1 rule: the primary still exists in this
            // library. Explicit inclusion bypasses that visibility predicate.
            assert_eq!(all.len(), usize::from(include_owned_items));
            if include_owned_items {
                assert_eq!(all[0].id, Uuid::from_u128(0xD00).to_string().to_uppercase());
                assert!(all[0].primary_version_id.is_some());
            }
        }
        for limit in [0, 1, 5, 100, -1] {
            for offset in [0, 1, 5, 20, 23, 99] {
                let filter = InternalItemsQuery {
                    limit: Some(limit),
                    start_index: Some(offset),
                    ..unpaged.clone()
                };
                let expected = full_row_page(&db, &filter).await;
                let actual = repository.get_items(&filter).await.expect("page");
                assert_eq!(actual.items, expected, "limit={limit}, offset={offset}");
                assert_eq!(
                    actual.total_record_count,
                    i32::try_from(all.len()).expect("count")
                );
                assert_eq!(actual.start_index, offset);
            }
        }
    }
    let by_name = InternalItemsQuery {
        order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
        limit: Some(5),
        start_index: Some(3),
        ..base
    };
    assert_eq!(
        repository
            .get_items(&by_name)
            .await
            .expect("name page")
            .items,
        full_row_page(&db, &by_name).await,
    );
}

/// A film's neighbours are the films beside it on the page, also among films
/// that tie on every sort key: they are read from the list's ids, unpaged,
/// by another statement than the page.
#[tokio::test]
async fn a_tied_films_neighbours_are_those_beside_it_on_the_page() {
    let (db, base) = movie_page_fixture().await;
    let repository = repo(&db);
    let page = InternalItemsQuery {
        limit: Some(100),
        ..base.clone()
    };
    let page = repository.get_item_list(&page).await.expect("page");
    let page: Vec<Uuid> = page.iter().map(|row| row.id.parse().unwrap()).collect();
    assert_eq!(page.len(), 23);
    for beside in page.windows(3) {
        let filter = InternalItemsQuery {
            adjacent_to: Some(beside[1]),
            ..base.clone()
        };
        let listed = repository.get_item_ids(&filter).await.expect("neighbours");
        assert_eq!(listed, beside);
    }
}

#[tokio::test]
async fn movie_page_hydration_plan_materializes_keys_before_primary_key_fetches() {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let db = sqlite_db().await;
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xB00)).await;
    let filter = InternalItemsQuery {
        user: Some(Arc::new(user)),
        include_item_types: vec![BaseItemKind::Movie],
        limit: Some(100),
        start_index: Some(1500),
        order_by: vec![
            (ItemSortBy::SortName, SortOrder::Ascending),
            (ItemSortBy::ProductionYear, SortOrder::Ascending),
        ],
        ..Default::default()
    };
    let (sql, args) = build_query(&filter, QueryShape::FullRows)
        .build()
        .into_parts();
    let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
    let plan = QueryBuilder::with_arguments(sql, args)
        .build()
        .fetch_all(db.pool())
        .await
        .expect("explain")
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(plan.contains("MATERIALIZE movie_page"), "{plan}");
    // The library is grouped once, for the page and for its total.
    assert_eq!(plan.matches("FOR GROUP BY").count(), 1, "{plan}");
    // Read twice: by the page, whose subquery is flattened away, and by the total.
    assert_eq!(plan.matches("SCAN movie_reps").count(), 2, "{plan}");
    assert!(!plan.contains("CO-ROUTINE bi"), "{plan}");
    let hydration = plan
        .split("SCAN movie_page")
        .nth(1)
        .expect("page drives hydration");
    assert!(
        hydration.contains("SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
        "{plan}"
    );
    assert!(
        !hydration.contains("SCAN bi"),
        "must not scan full library: {plan}"
    );
}

/// An ungrouped page sorts its rows' keys, then reads the page's rows by
/// rowid (gl-2152). Rows that tie on every sort key must come back in the
/// order today's full-row page gives them: the order of the index that drives
/// it. Here that is `IX_BaseItems_Type_TopParentId_StartDate`, and `StartDate`
/// runs against the insertion order, so a page driven by another index (or
/// read in rowid order) would turn the ties around. A one-column keys select
/// is driven by `IX_BaseItems_TopParentId_IsFolder_IsVirtualItem_DateCreated`
/// when the page filters `IsFolder` in one library, which is why the keys
/// select is as wide as `bi.*`. Every page, at every boundary, and its total
/// match today's statement.
#[tokio::test]
#[allow(clippy::too_many_lines)] // the fixture, then the matrix of pages
async fn a_keys_page_keeps_rows_ties_and_totals() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0x2150)).await;
    let (library, other_library) = (Uuid::from_u128(0x2151), Uuid::from_u128(0x2152));
    let mut rows = vec![
        item(library, BaseItemKind::CollectionFolder, "Music"),
        item(other_library, BaseItemKind::CollectionFolder, "Other"),
    ];
    for n in 0_u128..30 {
        let mut row = item(
            Uuid::from_u128(0x2200 + (n * 7) % 30),
            BaseItemKind::Audio,
            "Same",
        );
        row.album = Some(if n % 3 == 0 { "B" } else { "A" }.to_owned());
        row.sort_name = Some(if n % 4 == 0 { "other" } else { "same" }.to_owned());
        let epoch = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
        row.date_created = Some(epoch);
        let n_days = i64::try_from(n).expect("n");
        row.start_date = Some(epoch + chrono::Duration::days(100 - n_days));
        row.top_parent_id = Some(
            if n % 5 == 0 { other_library } else { library }
                .to_string()
                .to_uppercase(),
        );
        row.overview = Some(format!("Full payload for {n}: {}", "x".repeat(2048)));
        rows.push(row);
    }
    for row in &mut rows {
        row.id = row.id.to_uppercase();
    }
    persist.save_items(&rows).await.expect("save");
    sql::query(r#"UPDATE "BaseItems" SET "SortName" = NULL WHERE "Id" <= ? AND "Type" = ?"#)
        .bind(Uuid::from_u128(0x2203).to_string().to_uppercase())
        .bind(type_name(BaseItemKind::Audio))
        .execute(db.writer())
        .await
        .expect("nullable sort keys");
    let repository = repo(&db);
    let (asc, desc) = (SortOrder::Ascending, SortOrder::Descending);
    // The fixture turns ties around only under this index. (The driving
    // index also follows the `LIMIT` literal.)
    if is_sqlite(&db) {
        for (top_parent_ids, is_folder, limit) in [
            (vec![library, other_library], None, 4),
            (vec![library], Some(false), 100),
        ] {
            let filter = InternalItemsQuery {
                recursive: true,
                top_parent_ids,
                is_folder,
                include_item_types: vec![BaseItemKind::Audio],
                order_by: vec![(ItemSortBy::SortName, desc)],
                limit: Some(limit),
                ..Default::default()
            };
            let plan = plan_rows(
                &db,
                &filter,
                ferrofin_core::translate_query::QueryShape::FullRows,
            )
            .await;
            assert!(
                plan.iter().any(
                    |(_, _, detail)| detail.contains("IX_BaseItems_Type_TopParentId_StartDate")
                ),
                "{plan:?}"
            );
        }
    }
    let orders = [
        vec![],
        vec![(ItemSortBy::SortName, asc)],
        vec![(ItemSortBy::SortName, desc)],
        vec![(ItemSortBy::Name, asc)],
        vec![(ItemSortBy::Album, asc), (ItemSortBy::SortName, asc)],
        vec![(ItemSortBy::Album, desc), (ItemSortBy::SortName, asc)],
        vec![(ItemSortBy::DateCreated, desc)],
        vec![(ItemSortBy::StartDate, asc)],
    ];
    let mut pages = 0;
    for order_by in orders {
        for top_parent_ids in [vec![library], vec![library, other_library]] {
            for (user, is_folder) in [
                (None, None),
                (Some(Arc::new(user.clone())), None),
                (None, Some(false)),
            ] {
                let unpaged = InternalItemsQuery {
                    user,
                    recursive: true,
                    top_parent_ids: top_parent_ids.clone(),
                    is_folder,
                    include_item_types: vec![BaseItemKind::Audio],
                    order_by: order_by.clone(),
                    enable_total_record_count: true,
                    ..Default::default()
                };
                let all = full_row_page(&db, &unpaged).await;
                assert_eq!(all.len(), if top_parent_ids.len() == 1 { 24 } else { 30 });
                for limit in [1, 4, 7, 100] {
                    for offset in [0, 3, 7, 21, 29, 40] {
                        let filter = InternalItemsQuery {
                            limit: Some(limit),
                            start_index: Some(offset),
                            ..unpaged.clone()
                        };
                        let expected = full_row_page(&db, &filter).await;
                        let page = repository.get_items(&filter).await.expect("page");
                        assert_eq!(
                            page.items, expected,
                            "{order_by:?} in {top_parent_ids:?}, folders {is_folder:?}, \
                             limit={limit}, offset={offset}"
                        );
                        assert_eq!(
                            page.total_record_count,
                            i32::try_from(all.len()).expect("count")
                        );
                        pages += 1;
                    }
                }
            }
        }
    }
    assert_eq!(pages, 8 * 2 * 3 * 4 * 6);
}

/// The grouped browse picks one row per `PresentationUniqueKey` in a subquery
/// (`ApplyGroupingFilter`). Its plan is pinned: the filtered rows come off the
/// type index, the representatives are computed once as a list (never per
/// outer row), and the outer query fetches each one by its primary key.
#[tokio::test]
async fn grouped_browse_plan_computes_representatives_once() {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let db = sqlite_db().await;
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xB00)).await;
    let filter = InternalItemsQuery {
        user: Some(Arc::new(user)),
        recursive: true,
        include_item_types: vec![BaseItemKind::Movie],
        limit: Some(100),
        order_by: vec![(ItemSortBy::DateCreated, SortOrder::Descending)],
        ..Default::default()
    };
    let (sql, args) = build_query(&filter, QueryShape::FullRows)
        .build()
        .into_parts();
    let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
    let plan = QueryBuilder::with_arguments(sql, args)
        .build()
        .fetch_all(db.pool())
        .await
        .expect("explain")
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        plan.starts_with(
            "SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?) | LIST SUBQUERY"
        ),
        "the outer query probes the representatives by id: {plan}"
    );
    assert!(
        !plan.contains("CORRELATED LIST SUBQUERY"),
        "the representatives are computed once: {plan}"
    );
    let grouping = plan
        .split("CO-ROUTINE")
        .nth(1)
        .expect("the grouping runs as a co-routine");
    assert!(
        grouping.contains("SEARCH bi USING INDEX IX_BaseItems_Type_TopParentId_StartDate (Type=?)"),
        "{plan}"
    );
    assert!(
        !grouping.contains("SCAN bi"),
        "must not scan the library: {plan}"
    );
}

/// A library of movies and episodes for the grouped pages that carry their
/// own total: rows that tie on every sort key (inserted against id order, so
/// a change of driving order shows), a primary and its alternate sharing a
/// key in each kind, two rows with no key, which group as one, and a box set
/// outside the library that collapses two of the movies.
async fn grouped_page_fixture(db: Database) -> (Database, InternalItemsQuery) {
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xE00)).await;
    let library = Uuid::from_u128(0xE01);
    let id = |n: u128| Uuid::from_u128(0xE00 + n);
    let upper = |id: Uuid| id.to_string().to_uppercase();
    let at = |day: i64| chrono::DateTime::from_timestamp(1_700_000_000 + day * 86_400, 0);
    let mut rows = vec![item(library, BaseItemKind::CollectionFolder, "Mixed")];
    for n in (1_u128..=2).rev() {
        let mut series = item(id(0x10 + n), BaseItemKind::Series, "Show");
        series.is_folder = true;
        series.presentation_unique_key = Some(format!("series-{n}"));
        series.date_created = at(5);
        rows.push(series);
    }
    for n in (1_u128..=10).rev() {
        let mut movie = item(
            id(0x20 + n),
            BaseItemKind::Movie,
            &format!("Movie {}", n % 3),
        );
        movie.presentation_unique_key = (n < 9).then(|| format!("movie-{n}"));
        movie.date_created = at(i64::try_from(n % 4).expect("day"));
        movie.production_year = Some(2000);
        rows.push(movie);
    }
    for n in (1_u128..=8).rev() {
        let series = 0x10 + 1 + n % 2;
        let mut episode = item(
            id(0x40 + n),
            BaseItemKind::Episode,
            &format!("Episode {}", n / 4),
        );
        episode.presentation_unique_key = Some(format!("episode-{n}"));
        episode.series_id = Some(upper(id(series)));
        episode.series_name = Some(format!("Show {}", series - 0x10));
        episode.date_created = at(i64::try_from(n % 3).expect("day"));
        rows.push(episode);
    }
    // The alternates: a newer copy of a movie and of an episode under the
    // same key. The default browse hides each behind its primary; with owned
    // items included, a year filter can leave the movie's alternate alone.
    let mut alternate = item(id(0x60), BaseItemKind::Movie, "Movie 1");
    alternate.presentation_unique_key = Some("movie-1".to_owned());
    alternate.primary_version_id = Some(upper(id(0x21)));
    alternate.date_created = at(9);
    alternate.production_year = Some(1999);
    rows.push(alternate);
    let mut alternate = item(id(0x61), BaseItemKind::Episode, "Episode 0");
    alternate.presentation_unique_key = Some("episode-1".to_owned());
    alternate.primary_version_id = Some(upper(id(0x41)));
    alternate.date_created = at(9);
    rows.push(alternate);
    for row in &mut rows {
        row.id = row.id.to_uppercase();
        if row.type_ != type_name(BaseItemKind::CollectionFolder) {
            row.top_parent_id = Some(upper(library));
        }
    }
    let mut box_set = item(id(0x70), BaseItemKind::BoxSet, "Movie set");
    box_set.is_folder = true;
    box_set.presentation_unique_key = Some("box-set".to_owned());
    box_set.date_created = at(2);
    box_set.id = upper(id(0x70));
    rows.push(box_set);
    persist.save_items(&rows).await.expect("save");
    for (order, member) in [id(0x23), id(0x24)].into_iter().enumerate() {
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "ChildId", "ChildType", "SortOrder")
               VALUES (?, ?, 0, ?)"#,
        )
        .bind(upper(id(0x70)))
        .bind(upper(member))
        .bind(i64::try_from(order).expect("order"))
        .execute(db.writer())
        .await
        .expect("box set member");
    }
    // The writer fills a missing key; a guide airing has none.
    sql::query(r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = NULL WHERE "Id" IN (?, ?)"#)
        .bind(upper(id(0x29)))
        .bind(upper(id(0x2A)))
        .execute(db.writer())
        .await
        .expect("keyless rows");
    let base = InternalItemsQuery {
        user: Some(Arc::new(user)),
        recursive: true,
        top_parent_ids: vec![library],
        enable_total_record_count: true,
        ..Default::default()
    };
    (db, base)
}

/// The grouped pages of [`grouped_page_fixture`], in orders other than the
/// movies' default one (`movie_page_hydration_preserves_versions_filters_ties_and_totals`).
fn grouped_pages(base: &InternalItemsQuery) -> Vec<InternalItemsQuery> {
    let newest = vec![(ItemSortBy::DateCreated, SortOrder::Descending)];
    vec![
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie],
            order_by: newest.clone(),
            ..base.clone()
        },
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Episode],
            order_by: vec![
                (ItemSortBy::SeriesSortName, SortOrder::Ascending),
                (ItemSortBy::SortName, SortOrder::Ascending),
            ],
            ..base.clone()
        },
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie, BaseItemKind::Episode],
            order_by: newest.clone(),
            ..base.clone()
        },
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Series],
            order_by: vec![(ItemSortBy::SortName, SortOrder::Descending)],
            ..base.clone()
        },
        InternalItemsQuery {
            order_by: newest.clone(),
            ..base.clone()
        },
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie],
            include_owned_items: true,
            years: vec![1999],
            order_by: newest.clone(),
            ..base.clone()
        },
        // jellyfin-web's shows tab, and the orders with SQL of their own.
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Series],
            order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
            ..base.clone()
        },
        InternalItemsQuery {
            order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
            ..base.clone()
        },
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Series],
            order_by: vec![(ItemSortBy::SeriesDatePlayed, SortOrder::Descending)],
            ..base.clone()
        },
        InternalItemsQuery {
            search_term: Some("Movie".to_owned()),
            order_by: newest,
            ..base.clone()
        },
    ]
}

/// The box-set collapses of [`grouped_page_fixture`]: grouped, with the
/// movies collapsed (and a letter range, which the collapsed rows pass
/// through), every linked kind collapsed, and ungrouped.
fn collapsed_pages(base: &InternalItemsQuery) -> Vec<InternalItemsQuery> {
    let collapsed = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Movie, BaseItemKind::Series],
        collapse_box_set_items: Some(true),
        collapse_box_set_item_types: vec![BaseItemKind::Movie],
        order_by: vec![(ItemSortBy::DateCreated, SortOrder::Descending)],
        ..base.clone()
    };
    vec![
        collapsed.clone(),
        InternalItemsQuery {
            order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
            name_starts_with_or_greater: Some("Movie 1".to_owned()),
            ..collapsed.clone()
        },
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie],
            collapse_box_set_item_types: Vec::new(),
            ..collapsed.clone()
        },
        InternalItemsQuery {
            group_by_presentation_unique_key: false,
            ..collapsed
        },
    ]
}

/// A grouped page in any order, and a box-set collapse, carry their own
/// total, as the movies' default page does: `get_items` groups the library
/// once and sends no count statement (gl-2153).
#[tokio::test]
async fn a_grouped_page_and_its_total_are_one_statement() {
    sql_statements::record_statements();
    let (db, base) = grouped_page_fixture(test_db().await).await;
    let repository = repo(&db);
    for filter in grouped_pages(&base)
        .into_iter()
        .chain(collapsed_pages(&base))
    {
        let filter = InternalItemsQuery {
            limit: Some(1),
            ..filter
        };
        let (page, statements) = sql_statements::statements_of(repository.get_items(&filter)).await;
        let page = page.expect("page");
        assert_eq!(page.items.len(), 1, "{statements:#?}");
        if is_sqlite(&db) {
            assert!(
                !statements
                    .iter()
                    .any(|statement| statement.trim_start().starts_with("SELECT COUNT(*)")),
                "no count statement: {statements:#?}"
            );
            assert_eq!(
                statements
                    .iter()
                    .filter(|statement| {
                        statement.contains("page_reps") || statement.contains("collapsed_ids")
                    })
                    .count(),
                1,
                "{statements:#?}"
            );
        }
    }
}

/// The rows and the total of a counted grouped page are those of the page
/// statement and of the count statement it replaces, at every limit and
/// offset: rows that tie keep their order, the empty page past the end still
/// counts, and an uncounted or unpaged request answers the page's length.
#[tokio::test]
async fn a_grouped_page_carries_the_total_its_count_reported() {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let (db, base) = grouped_page_fixture(test_db().await).await;
    let repository = repo(&db);
    for grouped in grouped_pages(&base)
        .into_iter()
        .chain(collapsed_pages(&base))
    {
        let all: i64 = build_query(&grouped, QueryShape::GroupedCount)
            .build_query_scalar()
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert!(all > 0, "{grouped:?}");
        if grouped.collapse_box_set_items == Some(true) {
            let rows: Vec<BaseItemEntity> = build_query(&grouped, QueryShape::FullRows)
                .build_query_as()
                .fetch_all(db.pool())
                .await
                .expect("collapsed rows");
            assert!(
                rows.iter()
                    .any(|row| row.type_ == type_name(BaseItemKind::BoxSet)),
                "the set replaces its movies: {grouped:?}"
            );
        }
        for enable_total_record_count in [true, false] {
            for limit in [None, Some(-1), Some(0), Some(1), Some(3), Some(100)] {
                for offset in [0, 1, 4, 50] {
                    let filter = InternalItemsQuery {
                        enable_total_record_count,
                        limit,
                        start_index: Some(offset),
                        ..grouped.clone()
                    };
                    let expected: Vec<BaseItemEntity> = build_query(&filter, QueryShape::FullRows)
                        .build_query_as()
                        .fetch_all(db.pool())
                        .await
                        .expect("page");
                    let page = repository.get_items(&filter).await.expect("get_items");
                    let context = format!("{filter:?}");
                    assert_eq!(page.items, expected, "{context}");
                    let counted = enable_total_record_count && (limit.is_some() || offset > 0);
                    let total = if counted {
                        all
                    } else {
                        i64::try_from(expected.len()).expect("length")
                    };
                    assert_eq!(i64::from(page.total_record_count), total, "{context}");
                }
            }
        }
    }
}

/// `EXPLAIN QUERY PLAN` for `filter` in `shape`, as `(id, parent, detail)`.
async fn plan_rows(
    db: &Database,
    filter: &InternalItemsQuery,
    shape: ferrofin_core::translate_query::QueryShape,
) -> Vec<(i64, i64, String)> {
    let (sql, args) = ferrofin_core::translate_query::build_query(filter, shape)
        .build()
        .into_parts();
    let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
    QueryBuilder::with_arguments(sql, args)
        .build()
        .fetch_all(db.pool())
        .await
        .expect("explain")
        .iter()
        .map(|row| (row.get("id"), row.get("parent"), row.get("detail")))
        .collect()
}

/// A counted grouped page lists its groups once, for its rows and for its
/// total, and reads its rows as the uncounted page does: the plan of
/// `QueryShape::CountedRows` is that of `QueryShape::FullRows` with the
/// grouping materialized instead of run as a co-routine, and one more scan of
/// it for the total. So the driving loop, and the order in which rows that
/// tie reach the sort, are the page's. A box-set collapse already
/// materializes its collapsed rows, and its total scans them a second time.
#[tokio::test]
async fn a_counted_grouped_page_keeps_the_page_plan_and_groups_once() {
    use ferrofin_core::translate_query::QueryShape;

    let (db, base) = grouped_page_fixture(sqlite_db().await).await;
    let mut filters = grouped_pages(&base);
    for filter in grouped_pages(&base) {
        // A season's episodes, a search, a person and a played-state sort.
        filters.push(InternalItemsQuery {
            recursive: false,
            top_parent_ids: Vec::new(),
            parent_id: Uuid::from_u128(0xE05),
            ..filter.clone()
        });
        filters.push(InternalItemsQuery {
            search_term: Some("Movie".to_owned()),
            ..filter.clone()
        });
        filters.push(InternalItemsQuery {
            person: Some("Chris Maker".to_owned()),
            ..filter.clone()
        });
        filters.push(InternalItemsQuery {
            order_by: vec![(ItemSortBy::PlayCount, SortOrder::Descending)],
            ..filter
        });
    }
    filters.extend(collapsed_pages(&base));
    // Each line as `<depth> <detail>`, numbered subqueries unnumbered and the
    // grouping named alike in both forms, without the subtree of `skip`.
    let numbers = regex::Regex::new(r"(subquery-|SUBQUERY )\d+").expect("regex");
    let lines = |rows: &[(i64, i64, String)], skip: Option<i64>| {
        let mut depth = std::collections::HashMap::from([(0_i64, 0_usize)]);
        let mut skipped = std::collections::HashSet::new();
        let mut lines = Vec::new();
        for (id, parent, detail) in rows {
            let level = depth.get(parent).copied().unwrap_or(0) + 1;
            depth.insert(*id, level);
            if skip == Some(*id) || skipped.contains(parent) {
                skipped.insert(*id);
                continue;
            }
            let detail = numbers
                .replace_all(detail, "${1}N")
                .replace("CO-ROUTINE (subquery-N)", "GROUPS")
                .replace("MATERIALIZE page_reps", "GROUPS")
                .replace("SCAN (subquery-N)", "SCAN GROUPS")
                .replace("SCAN page_reps", "SCAN GROUPS");
            lines.push(format!("{level} {detail}"));
        }
        lines
    };
    for filter in filters {
        let filter = InternalItemsQuery {
            limit: Some(100),
            ..filter
        };
        let page = plan_rows(&db, &filter, QueryShape::FullRows).await;
        let counted = plan_rows(&db, &filter, QueryShape::CountedRows).await;
        let details: Vec<&str> = counted.iter().map(|(_, _, d)| d.as_str()).collect();
        let lines_of = |line: &str| details.iter().filter(|d| **d == line).count();
        let (grouped, read) = if filter.collapse_box_set_items == Some(true) {
            assert_eq!(lines_of("MATERIALIZE candidate_ids"), 1, "{details:#?}");
            let by_child = "SEARCH link USING INDEX IX_LinkedChildren_ChildId_ChildType (ChildId=? AND ChildType=?) LEFT-JOIN";
            assert_eq!(lines_of(by_child), 1, "{details:#?}");
            ("MATERIALIZE collapsed_ids", "SCAN collapsed_ids")
        } else {
            ("MATERIALIZE page_reps", "SCAN page_reps")
        };
        assert_eq!(lines_of(grouped), 1, "grouped once: {details:#?}");
        assert_eq!(
            lines_of(read),
            2,
            "read by the page and by its total: {details:#?}"
        );
        // The total: one scalar subquery of the statement itself.
        let total = counted
            .iter()
            .find(|(_, parent, detail)| *parent == 0 && detail.starts_with("SCALAR SUBQUERY"))
            .map(|(id, _, _)| *id);
        assert!(total.is_some(), "{details:#?}");
        assert_eq!(lines(&counted, total), lines(&page, None), "{filter:?}");
    }
}

/// `Person` and `PersonIds` (movie recommendations' "directed by" and
/// "starring", `/Items?person=`, a person's filmography) start from the
/// person: the credited items are listed once from `IX_Peoples_Name` (and the
/// `Peoples` primary key for `PersonIds`) and the map's `PeopleId` index, and
/// the items are sought by id, in a library scope or none (the `+bi."Type"`
/// pin). Never a walk of every item in scope with its credits tested per row
/// (gl-1945), never a scan of `Peoples` or of the map.
#[tokio::test]
#[allow(clippy::too_many_lines)] // every person filter shape, scoped and not
async fn person_filters_plan_starts_from_the_persons_credits() {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let db = sqlite_db().await;
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xB10)).await;
    let by_name = InternalItemsQuery {
        user: Some(Arc::new(user.clone())),
        include_item_types: vec![BaseItemKind::Movie],
        person: Some("Chris Maker".to_owned()),
        limit: Some(7),
        ..Default::default()
    };
    // Three ids, padded to four binds.
    let by_id = InternalItemsQuery {
        person: None,
        person_ids: vec![
            Uuid::from_u128(0xB11),
            Uuid::from_u128(0xB13),
            Uuid::from_u128(0xB14),
        ],
        ..by_name.clone()
    };
    // `next_person_category`'s query: unplayed movies of one person, grouped.
    let recommendation = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Movie, BaseItemKind::Trailer],
        is_movie: Some(true),
        recursive: true,
        is_played: Some(false),
        top_parent_ids: vec![Uuid::from_u128(0xB12)],
        enable_group_by_metadata_key: true,
        ..by_name.clone()
    };
    let scoped = |filter: &InternalItemsQuery| InternalItemsQuery {
        top_parent_ids: vec![Uuid::from_u128(0xB12)],
        ..filter.clone()
    };
    // jellyfin-web's `sortBy=SortName` page, which leaves the sort index
    // available for an ordered walk.
    let by_sort_name = |filter: &InternalItemsQuery| InternalItemsQuery {
        order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
        ..scoped(filter)
    };
    let mut filters = Vec::new();
    for filter in [
        scoped(&by_name),
        scoped(&by_id),
        by_sort_name(&by_name),
        by_sort_name(&by_id),
        by_name,
        by_id,
        recommendation,
    ] {
        for person_types in [Vec::new(), vec!["Director".to_owned()]] {
            let filter = InternalItemsQuery {
                person_types,
                ..filter.clone()
            };
            // Each page's `TotalRecordCount` comes from its own statement.
            filters.push((filter.clone(), QueryShape::GroupedCount));
            filters.push((filter, QueryShape::FullRows));
        }
    }
    for (filter, shape) in filters {
        let (sql, args) = build_query(&filter, shape).build().into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        let has = |line: &str| plan.iter().any(|l| l == line);
        assert!(
            has("SEARCH pp USING INDEX IX_Peoples_Name (Name=?)"),
            "{plan:?}"
        );
        if !filter.person_ids.is_empty() {
            assert!(
                has("SEARCH pp USING INDEX sqlite_autoindex_Peoples_1 (Id=?)"),
                "{plan:?}"
            );
        }
        assert!(
            has("SEARCH pm USING COVERING INDEX IX_PeopleBaseItemMap_PeopleId_ItemId (PeopleId=?)"),
            "{plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|l| l.starts_with("SEARCH pm ") && l.contains("(ItemId=?")),
            "the map is never probed item by item: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|l| ["SCAN pp", "SCAN pm", "SCAN bi", "SCAN BaseItems"]
                    .iter()
                    .any(|scan| l.starts_with(scan))),
            "{plan:?}"
        );
        // Every `BaseItems` access is a seek by id: the person's items, or
        // the grouped representatives' fetch.
        assert!(plan.iter().any(|l| l.starts_with("SEARCH bi ")), "{plan:?}");
        for access in plan.iter().filter(|l| l.starts_with("SEARCH bi ")) {
            let terms = access
                .rsplit_once('(')
                .map_or("", |(_, terms)| terms.trim_end_matches(')'));
            assert!(
                terms.split(" AND ").any(|term| term == "Id=?"),
                "{access}: {plan:?}"
            );
        }
    }
}

#[tokio::test]
async fn person_types_restrict_the_matching_credit() {
    // TranslateQuery: `f.People.Name == filter.Person && (personTypes.Length == 0
    // || personTypes.Contains(f.People.PersonType))`, and the same for PersonIds.
    use ferrofin_core::people_repository::FerrofinPeopleRepository;
    use ferrofin_db::entities::base_items::PeopleEntity;
    use ferrofin_traits::persistence::PeopleRepository as _;

    let db = test_db().await;
    let acted = Uuid::from_u128(0xB21);
    let directed = Uuid::from_u128(0xB22);
    for (id, name) in [(acted, "Acted"), (directed, "Directed")] {
        // The DB GUID form, which the credit writer keys its rows by.
        let movie = BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            ..item(id, BaseItemKind::Movie, name)
        };
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[movie])
            .await
            .expect("seed");
    }
    for (id, person_type) in [(acted, "Actor"), (directed, "Director")] {
        FerrofinPeopleRepository::new(db.clone())
            .update_people(
                id,
                &[PeopleEntity {
                    name: "Chris Maker".to_owned(),
                    person_type: Some(person_type.to_owned()),
                    ..PeopleEntity::default()
                }],
            )
            .await
            .expect("credit");
    }
    let names = |filter: InternalItemsQuery| {
        let db = db.clone();
        async move {
            let mut names: Vec<String> = repo(&db)
                .get_item_list(&filter)
                .await
                .expect("items")
                .into_iter()
                .filter_map(|i| i.name)
                .collect();
            names.sort();
            names
        }
    };
    let by_name = |person_types: Vec<String>| InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Movie],
        person: Some("Chris Maker".to_owned()),
        person_types,
        ..Default::default()
    };
    assert_eq!(names(by_name(Vec::new())).await, ["Acted", "Directed"]);
    assert_eq!(
        names(by_name(vec!["Director".to_owned()])).await,
        ["Directed"]
    );

    // The PersonIds arm, through its name bridge: the browsable Person item's
    // id resolves to the credited name.
    let person = Uuid::from_u128(0xB23);
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(person),
            ..item(person, BaseItemKind::Person, "Chris Maker")
        }])
        .await
        .expect("seed person");
    let by_id = |person_types: Vec<String>| InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Movie],
        person_ids: vec![person],
        person_types,
        ..Default::default()
    };
    assert_eq!(names(by_id(Vec::new())).await, ["Acted", "Directed"]);
    assert_eq!(
        names(by_id(vec!["Director".to_owned()])).await,
        ["Directed"]
    );
}

/// The person filters match each credited item once, whatever shape its
/// credits take, with the same rows as the correlated `EXISTS` they were
/// before gl-1945: one person credited under two roles, an actor and a
/// director `Peoples` row of one name, an episode credit, a `PersonIds` id
/// that is a `Peoples` row id, a name in another case, both arms at once, and
/// a movie recommendation category's unplayed, grouped query.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one library and cast, every filter shape
async fn person_filters_match_each_credited_item_once() {
    use ferrofin_core::people_repository::FerrofinPeopleRepository;
    use ferrofin_db::entities::base_items::PeopleEntity;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_traits::persistence::PeopleRepository as _;

    let db = test_db().await;
    let library = Uuid::from_u128(0xB30);
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xB31)).await;
    let credit = |name: &str, person_type: &str, role: &str| PeopleEntity {
        name: name.to_owned(),
        person_type: Some(person_type.to_owned()),
        role: Some(role.to_owned()),
        ..PeopleEntity::default()
    };
    let cast = [
        (
            0xB41,
            BaseItemKind::Movie,
            "Acted",
            vec![credit("Chris Maker", "Actor", "Hero")],
        ),
        (
            0xB42,
            BaseItemKind::Movie,
            "Directed",
            vec![credit("Chris Maker", "Director", "")],
        ),
        (
            0xB43,
            BaseItemKind::Movie,
            "Both",
            vec![
                credit("Chris Maker", "Actor", "Twin A"),
                credit("Chris Maker", "Actor", "Twin B"),
                credit("Chris Maker", "Director", ""),
                credit("Pat Other", "Actor", "Rival"),
            ],
        ),
        (
            0xB44,
            BaseItemKind::Movie,
            "Other",
            vec![credit("Pat Other", "Actor", "Lead")],
        ),
        (0xB45, BaseItemKind::Movie, "Uncredited", Vec::new()),
        (
            0xB46,
            BaseItemKind::Episode,
            "Pilot",
            vec![credit("Chris Maker", "GuestStar", "Self")],
        ),
    ];
    let mut rows = vec![BaseItemEntity {
        id: guid_to_db(library),
        ..item(library, BaseItemKind::CollectionFolder, "Library")
    }];
    for (id, kind, name, _) in &cast {
        let id = Uuid::from_u128(*id);
        rows.push(BaseItemEntity {
            id: guid_to_db(id),
            top_parent_id: Some(guid_to_db(library)),
            ..item(id, *kind, name)
        });
    }
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&rows)
        .await
        .expect("seed");
    let people = FerrofinPeopleRepository::new(db.clone());
    for (id, _, _, credits) in &cast {
        people
            .update_people(Uuid::from_u128(*id), credits)
            .await
            .expect("credit");
    }
    sql::query(
        r#"INSERT INTO "UserData"
           ("ItemId","UserId","CustomDataKey","IsFavorite","PlayCount","PlaybackPositionTicks","Played")
           VALUES (?1,?2,?3,0,1,0,1)"#,
    )
    .bind(guid_to_db(Uuid::from_u128(0xB41)))
    .bind(user.id.clone())
    .bind(Uuid::from_u128(0xB41).to_string())
    .execute(db.writer())
    .await
    .expect("Acted is played");
    // A browsable Person item of Chris's name, and Pat's `Peoples` row.
    let person = Uuid::from_u128(0xB33);
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[BaseItemEntity {
            id: guid_to_db(person),
            ..item(person, BaseItemKind::Person, "Chris Maker")
        }])
        .await
        .expect("seed person");
    let pat: String = sql::query_scalar(r#"SELECT "Id" FROM "Peoples" WHERE "Name" = ?1"#)
        .bind("Pat Other")
        .fetch_one(db.pool())
        .await
        .expect("Pat's row");
    let pat = Uuid::parse_str(&pat).expect("a GUID");

    let types = |types: &[&str]| types.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>();
    let base = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Movie, BaseItemKind::Episode],
        ..Default::default()
    };
    let by_name = |name: &str, person_types: &[&str]| InternalItemsQuery {
        person: Some(name.to_owned()),
        person_types: types(person_types),
        ..base.clone()
    };
    let by_ids = |person_ids: Vec<Uuid>, person_types: &[&str]| InternalItemsQuery {
        person_ids,
        person_types: types(person_types),
        ..base.clone()
    };
    let recommendation = |person_types: &[&str]| InternalItemsQuery {
        user: Some(Arc::new(user.clone())),
        include_item_types: vec![BaseItemKind::Movie],
        is_movie: Some(true),
        recursive: true,
        is_played: Some(false),
        enable_group_by_metadata_key: true,
        ..by_name("Chris Maker", person_types)
    };
    let cases: Vec<(InternalItemsQuery, &[&str])> = vec![
        (
            by_name("Chris Maker", &[]),
            &["Acted", "Both", "Directed", "Pilot"],
        ),
        (by_name("Chris Maker", &["Director"]), &["Both", "Directed"]),
        (
            by_name("Chris Maker", &["Actor", "GuestStar"]),
            &["Acted", "Both", "Pilot"],
        ),
        (by_name("Chris Maker", &["Producer"]), &[]),
        (by_name("chris maker", &[]), &[]),
        (by_name("Pat Other", &[]), &["Both", "Other"]),
        (by_name("Nobody", &[]), &[]),
        (
            by_ids(vec![person], &[]),
            &["Acted", "Both", "Directed", "Pilot"],
        ),
        (by_ids(vec![person], &["Director"]), &["Both", "Directed"]),
        (by_ids(vec![pat], &[]), &["Both", "Other"]),
        (
            by_ids(vec![person, pat], &[]),
            &["Acted", "Both", "Directed", "Other", "Pilot"],
        ),
        (by_ids(vec![pat], &["Director"]), &[]),
        (by_ids(vec![Uuid::from_u128(0xB4F)], &[]), &[]),
        (
            InternalItemsQuery {
                person_ids: vec![pat],
                ..by_name("Chris Maker", &[])
            },
            &["Both"],
        ),
        (recommendation(&[]), &["Both", "Directed"]),
        (recommendation(&["Director"]), &["Both", "Directed"]),
        (recommendation(&["Actor"]), &["Both"]),
    ];
    for (filter, expected) in cases {
        let mut names: Vec<String> = repo(&db)
            .get_item_list(&filter)
            .await
            .expect("items")
            .into_iter()
            .filter_map(|i| i.name)
            .collect();
        names.sort();
        assert_eq!(
            names, expected,
            "person {:?}, ids {:?}, types {:?}, played {:?}",
            filter.person, filter.person_ids, filter.person_types, filter.is_played
        );
    }
}

#[tokio::test]
async fn movie_page_hydration_leaves_other_query_plans_unchanged() {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let db = test_db().await;
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xB00)).await;
    let filter = InternalItemsQuery {
        user: Some(Arc::new(user)),
        include_item_types: vec![BaseItemKind::Movie],
        limit: Some(100),
        order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
        ..Default::default()
    };
    for other in vec![
        InternalItemsQuery {
            search_term: Some("Movie".to_owned()),
            ..filter.clone()
        },
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Series],
            ..filter.clone()
        },
        InternalItemsQuery {
            user: None,
            ..filter.clone()
        },
        InternalItemsQuery {
            group_by_presentation_unique_key: false,
            ..filter.clone()
        },
        InternalItemsQuery {
            limit: None,
            ..filter.clone()
        },
        InternalItemsQuery {
            limit: Some(0),
            ..filter.clone()
        },
        InternalItemsQuery {
            limit: Some(-1),
            ..filter.clone()
        },
        InternalItemsQuery {
            order_by: vec![(ItemSortBy::SortName, SortOrder::Descending)],
            ..filter.clone()
        },
        InternalItemsQuery {
            order_by: vec![(ItemSortBy::Random, SortOrder::Ascending)],
            ..filter.clone()
        },
        InternalItemsQuery {
            order_by: vec![(ItemSortBy::PlayCount, SortOrder::Descending)],
            ..filter.clone()
        },
        InternalItemsQuery {
            virtual_child_parent_id: Some(Uuid::from_u128(1)),
            ..filter.clone()
        },
    ] {
        assert!(
            !build_query(&other, QueryShape::FullRows)
                .sql()
                .contains("movie_page")
        );
    }
    for shape in [
        QueryShape::IdsOnly,
        QueryShape::IdAndCleanName,
        QueryShape::Count,
        QueryShape::GroupedCount,
        QueryShape::TypeCounts,
    ] {
        assert!(!build_query(&filter, shape).sql().contains("movie_page"));
    }
}

#[tokio::test]
async fn save_then_retrieve_roundtrips() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);

    let id = Uuid::from_u128(0x1001);
    persist
        .save_items(&[item(id, BaseItemKind::Movie, "Blade Runner")])
        .await
        .expect("save");

    let got = repository.retrieve_item(id).await.expect("retrieve");
    let got = got.expect("row present");
    assert_eq!(got.name.as_deref(), Some("Blade Runner"));
    assert!(got.is_movie);
    assert_eq!(got.type_, type_name(BaseItemKind::Movie));
}

/// `locked_item_ids` answers the library scan's "which items has the user
/// locked?" question for the whole database in one query. It must return
/// exactly the `IsLocked = 1` rows — a scan that got back everything would
/// stop refreshing unlocked items, and one that got back nothing would
/// trample a locked item's user-owned metadata.
#[tokio::test]
async fn locked_item_ids_returns_only_locked_rows() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);

    let unlocked = Uuid::from_u128(0x2001);
    let locked_a = Uuid::from_u128(0x2002);
    let locked_b = Uuid::from_u128(0x2003);
    let mut rows = vec![
        item(unlocked, BaseItemKind::Movie, "Open"),
        item(locked_a, BaseItemKind::Movie, "Pinned"),
        item(locked_b, BaseItemKind::Series, "Also Pinned"),
    ];
    rows[1].is_locked = true;
    rows[2].is_locked = true;
    persist.save_items(&rows).await.expect("save");

    let mut got = repository.locked_item_ids().await.expect("locked ids");
    got.sort();
    assert_eq!(got, vec![locked_a, locked_b]);
    assert!(
        !got.contains(&unlocked),
        "unlocked rows must not be returned"
    );
}

/// An empty answer on a library with nothing locked — the overwhelmingly
/// common case, and the one the scan pays for on every run.
#[tokio::test]
async fn locked_item_ids_is_empty_when_nothing_is_locked() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);

    persist
        .save_items(&[item(Uuid::from_u128(0x2010), BaseItemKind::Movie, "Open")])
        .await
        .expect("save");

    let locked_item_ids = repository.locked_item_ids().await.expect("locked ids");
    assert!(locked_item_ids.is_empty(), "{locked_item_ids:?}");
}

#[tokio::test]
async fn retrieve_rejects_nil_and_misses_absent() {
    let db = test_db().await;
    let repository = repo(&db);
    assert!(repository.retrieve_item(Uuid::nil()).await.is_err());
    assert!(
        repository
            .retrieve_item(Uuid::from_u128(0xDEAD))
            .await
            .expect("query")
            .is_none()
    );
}

/// `retrieve_items` is the library scan's stored-row pre-read. Asked for more
/// ids than one host-variable chunk holds, it must split the read without
/// truncating or duplicating, return the whole row, and simply leave out ids
/// that have no row (that absence is how the scan tells a new item).
#[tokio::test]
async fn retrieve_items_reads_across_chunks_and_skips_missing_ids() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);

    // Several read chunks of stored rows (1,250), with a missing id after each one.
    let stored_count = ferrofin_db::BATCH_BIND_CHUNK * 2 + ferrofin_db::BATCH_BIND_CHUNK / 2;
    let mut rows = Vec::new();
    let mut asked = Vec::new();
    for i in 0..stored_count {
        let id = Uuid::from_u128(0x3_0000 + i as u128);
        let mut row = item(id, BaseItemKind::Episode, &format!("Episode {i}"));
        // The stored id form (`item` uses the display form, which only
        // matches for ids without hex letters).
        row.id = ferrofin_db::store::guid_to_db(id);
        row.overview = Some(format!("Synopsis {i}"));
        rows.push(row);
        asked.push(id);
        asked.push(Uuid::from_u128(0x9_0000 + i as u128));
    }
    rows[7].is_locked = true;
    persist.save_items(&rows).await.expect("seed");

    let got = repository.retrieve_items(&asked).await.expect("retrieve");
    assert_eq!(
        got.len(),
        stored_count,
        "one row per stored id, none per missing id"
    );
    let mut ids: Vec<Uuid> = got
        .iter()
        .map(|row| Uuid::parse_str(&row.id).expect("id parses back"))
        .collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), stored_count, "no row is returned twice");
    assert!(
        ids.iter().all(|id| id.as_u128() < 0x9_0000),
        "no missing id"
    );

    // The whole row comes back, not a projection.
    let seventh = got
        .iter()
        .find(|row| Uuid::parse_str(&row.id).ok() == Some(Uuid::from_u128(0x3_0007)))
        .expect("the seventh row");
    assert_eq!(seventh.name.as_deref(), Some("Episode 7"));
    assert_eq!(seventh.overview.as_deref(), Some("Synopsis 7"));
    assert_eq!(seventh.type_, type_name(BaseItemKind::Episode));
    assert!(seventh.is_locked);

    // Nothing asked, nothing read; only missing ids, nothing returned.
    let items = repository.retrieve_items(&[]).await.expect("empty");
    assert!(items.is_empty(), "{items:?}");
    let items = repository
        .retrieve_items(&[Uuid::from_u128(0xDEAD)])
        .await
        .expect("missing");
    assert!(items.is_empty(), "{items:?}");
}

#[tokio::test]
async fn include_item_types_filters_by_kind() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    persist
        .save_items(&[
            item(Uuid::from_u128(0x501), BaseItemKind::Movie, "A Movie"),
            item(Uuid::from_u128(0x502), BaseItemKind::Series, "A Series"),
            item(Uuid::from_u128(0x503), BaseItemKind::Movie, "B Movie"),
        ])
        .await
        .expect("save");

    let movies = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Movie],
        ..Default::default()
    };
    let rows = repository.get_item_list(&movies).await.expect("list");
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r.type_ == type_name(BaseItemKind::Movie))
    );

    // The placeholder row is always excluded.
    let all = repository
        .get_item_list(&InternalItemsQuery::default())
        .await
        .expect("list all");
    assert_eq!(all.len(), 3);
}

#[tokio::test]
async fn name_and_ordering_translate() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    persist
        .save_items(&[
            item(Uuid::from_u128(10), BaseItemKind::Movie, "Zodiac"),
            item(Uuid::from_u128(11), BaseItemKind::Movie, "Amelie"),
            item(Uuid::from_u128(12), BaseItemKind::Movie, "Memento"),
        ])
        .await
        .expect("save");

    // Default order is SortName ascending.
    let ordered = repository
        .get_item_list(&InternalItemsQuery::default())
        .await
        .expect("list");
    let names: Vec<_> = ordered.iter().filter_map(|r| r.name.clone()).collect();
    assert_eq!(names, vec!["Amelie", "Memento", "Zodiac"]);

    // Exact clean-name match.
    let by_name = InternalItemsQuery {
        name: Some("Memento".to_owned()),
        ..Default::default()
    };
    let hit = repository.get_item_list(&by_name).await.expect("list");
    assert_eq!(hit.len(), 1);
    assert_eq!(hit[0].name.as_deref(), Some("Memento"));
}

/// `sortBy=Name` (jellyfin-web's Songs "Track name") orders by `CleanName`,
/// as upstream `OrderMapper` maps it — not by the `SortName`, which for a
/// track is `{disc} - {track} - {name}` and so would give track order.
#[tokio::test]
async fn name_sort_orders_by_clean_name_not_sort_name() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let track = |id: u128, number: &str, name: &str| {
        let mut row = item(Uuid::from_u128(id), BaseItemKind::Audio, name);
        row.sort_name = Some(format!("0001 - {number} - {name}"));
        row
    };
    persist
        .save_items(&[
            track(0xC01, "0001", "Zebra"),
            track(0xC02, "0002", "Apple"),
            track(0xC03, "0003", "Mango"),
        ])
        .await
        .expect("save");

    for (order, expected) in [
        (SortOrder::Ascending, ["Apple", "Mango", "Zebra"]),
        (SortOrder::Descending, ["Zebra", "Mango", "Apple"]),
    ] {
        let rows = repository
            .get_item_list(&InternalItemsQuery {
                order_by: vec![(ItemSortBy::Name, order)],
                ..Default::default()
            })
            .await
            .expect("query");
        let names: Vec<_> = rows.iter().filter_map(|r| r.name.as_deref()).collect();
        assert_eq!(names, expected, "sortBy=Name {order:?}");
    }
}

/// Jellyfin 12.2 `ArtistNameLookupTests.GetArtist_UsesSameNormalizedNameAsFindArtists`
/// (PR 18005): `GetArtist(name)` (the `Name` filter, as the album refresh's
/// `music_artist_ids` runs it) and `GetArtists([name])` (`find_artists`) both
/// match the artist row on `CleanName`, never a same-named `Person`, and the
/// single lookup seeks `IX_BaseItems_Type_CleanName`.
#[rstest::rstest]
#[case("Björk", "bjork")]
#[case("AC/DC", "ac dc")]
#[case("An Artist", " AN   ARTIST ")]
#[case("Artist", "ARTIST")]
#[tokio::test]
async fn artist_lookups_match_on_the_clean_name(#[case] stored: &str, #[case] requested: &str) {
    use ferrofin_core::FerrofinLinkedChildrenService;
    use ferrofin_core::translate_query::{QueryShape, build_query};
    use ferrofin_traits::persistence::LinkedChildrenService as _;

    let db = test_db().await;
    let (artist, person) = (Uuid::new_v4(), Uuid::new_v4());
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[
            item(artist, BaseItemKind::MusicArtist, stored),
            item(person, BaseItemKind::Person, stored),
        ])
        .await
        .expect("seed");

    let filter = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::MusicArtist],
        name: Some(requested.to_owned()),
        ..Default::default()
    };
    let found = repo(&db).get_item_list(&filter).await.expect("by name");
    let ids: Vec<_> = found
        .iter()
        .map(|r| Uuid::parse_str(&r.id).unwrap())
        .collect();
    assert_eq!(ids, [artist]);

    if is_sqlite(&db) {
        let (sql, args) = build_query(&filter, QueryShape::FullRows)
            .build()
            .into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains("IX_BaseItems_Type_CleanName (Type=? AND CleanName=?)"),
            "{plan}"
        );
    }

    let found = FerrofinLinkedChildrenService::new(db)
        .find_artists(&[requested.to_owned(), "absent".to_owned()])
        .await
        .expect("find");
    let ids: Vec<_> = found[requested]
        .iter()
        .map(|r| Uuid::parse_str(&r.id).unwrap())
        .collect();
    assert_eq!(ids, [artist]);
    assert!(!found.contains_key("absent"));
}

/// `LibraryManager::get_named_item_ids` resolves a whole list of names in one
/// `CleanName IN (…)` over the id/clean-name projection: the DTO prefetch and
/// the `GET` `studios`/`artists` name filters (gl-856). At every padded list
/// length it seeks `IX_BaseItems_Type_CleanName` and never scans `BaseItems`.
#[tokio::test]
async fn named_item_id_lookup_seeks_the_type_clean_name_index() {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let db = sqlite_db().await;
    for n in (0..=ferrofin_db::PADDED_LIST_MAX.ilog2()).map(|k| 1_usize << k) {
        let filter = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Studio],
            names: Vec::from_fn(n, |i| format!("Studio {i}")),
            ..Default::default()
        };
        let (sql, args) = build_query(&filter, QueryShape::IdAndCleanName)
            .build()
            .into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains(
                "SEARCH bi USING INDEX IX_BaseItems_Type_CleanName (Type=? AND CleanName=?)"
            ) && !plan.contains("SCAN bi"),
            "{n} names: {plan}"
        );
    }
}

/// A typed `sortBy=Name` page keeps the sort it had while `Name` fell back to
/// `SortName`: the pinned `+CleanName` stops `IX_BaseItems_Type_CleanName`
/// from walking every row of the type, in every library, to fill one page.
#[tokio::test]
async fn name_sort_plan_sorts_rather_than_walking_the_clean_name_index() {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let db = sqlite_db().await;
    for order in [SortOrder::Ascending, SortOrder::Descending] {
        let filter = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Audio],
            top_parent_ids: vec![Uuid::from_u128(0xC10)],
            limit: Some(100),
            order_by: vec![(ItemSortBy::Name, order)],
            ..Default::default()
        };
        let (sql, args) = build_query(&filter, QueryShape::FullRows)
            .build()
            .into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "{order:?}: {plan}"
        );
    }
}

/// `ItemSortBy::Random` has to reach the database as a per-row draw.
///
/// Two failure modes this pins, both of which pass every other test in this
/// file: the random expression is a function Ferrofin registers itself, so a
/// pool it never reached fails the query outright; and a single evaluation
/// hoisted out of the row loop would return the same page, in the same order,
/// on every call while still looking like a working endpoint.
#[tokio::test]
async fn random_order_draws_a_fresh_page_each_call() {
    use std::collections::HashSet;

    const LIBRARY: u128 = 40;
    const PAGE: usize = 5;
    const CALLS: usize = 20;

    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    for i in 0..LIBRARY {
        persist
            .save_items(&[item(
                Uuid::from_u128(0x9000 + i),
                BaseItemKind::Movie,
                &format!("Movie {i:02}"),
            )])
            .await
            .expect("save");
    }

    let query = InternalItemsQuery {
        order_by: vec![(ItemSortBy::Random, SortOrder::Descending)],
        limit: Some(i32::try_from(PAGE).expect("page fits")),
        ..Default::default()
    };
    let mut pages: Vec<Vec<String>> = Vec::with_capacity(CALLS);
    for _ in 0..CALLS {
        let rows = repository
            .get_item_list(&query)
            .await
            .expect("random-ordered page");
        assert_eq!(rows.len(), PAGE);
        pages.push(rows.iter().map(|r| r.id.clone()).collect());
    }

    // C(40,5) orderings: two calls agreeing by luck is a ~1-in-10^7 event, so
    // repeats mean the draw is not being made per call.
    let distinct: HashSet<&Vec<String>> = pages.iter().collect();
    assert!(
        distinct.len() >= CALLS - 1,
        "random pages repeat: {} distinct of {CALLS}",
        distinct.len()
    );

    // ...and the draw must range over the whole library, not a fixed corner of
    // it. Each item is missed with probability (1 - 5/40)^20 ~= 0.07, so ~37 of
    // 40 show up; 30 leaves a wide margin.
    let seen: HashSet<&String> = pages.iter().flatten().collect();
    assert!(
        seen.len() >= 30,
        "random draw confined to {} of {LIBRARY} items",
        seen.len()
    );
}

#[tokio::test]
async fn paging_limits_and_reports_total() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    for i in 0..5u128 {
        persist
            .save_items(&[item(
                Uuid::from_u128(100 + i),
                BaseItemKind::Movie,
                &format!("Movie {i}"),
            )])
            .await
            .expect("save");
    }

    let page = InternalItemsQuery {
        limit: Some(2),
        start_index: Some(1),
        ..Default::default()
    };
    let result = repository.get_items(&page).await.expect("get_items");
    assert_eq!(result.items.len(), 2);
    assert_eq!(result.start_index, 1);
    assert_eq!(result.total_record_count, 5);
}

/// Rows that tie on every sort key come in an order of the database's own, so
/// a page has to cut the same order as the page before it: every row comes
/// once, in a plain list as in a grouped one. PostgreSQL also sorts
/// and joins a large table with other plans than a handful of rows.
#[tokio::test]
async fn pages_of_tied_rows_hold_every_row_once() {
    const ROWS: usize = 20_001;
    // The last page holds one row.
    const PAGE: usize = 4_000;
    let db = test_db().await;
    let mut library = item(
        Uuid::from_u128(0xA01),
        BaseItemKind::CollectionFolder,
        "Films",
    );
    library.id = library.id.to_uppercase();
    let persist = FerrofinItemPersistenceService::new(db.clone());
    persist
        .save_items(std::slice::from_ref(&library))
        .await
        .expect("library");
    let ids: Vec<String> = (0..ROWS)
        .map(|n| ferrofin_db::store::guid_to_db(Uuid::from_u128(0xA_0000 + n as u128)))
        .collect();
    // Every row has the same `SortName`, and one in sixteen no rating.
    sql::query(
        r#"INSERT INTO "BaseItems" ("Id", "Type", "Name", "SortName", "CommunityRating",
             "PresentationUniqueKey", "TopParentId", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
             "IsRepeat", "IsSeries", "IsVirtualItem")
           SELECT value, ?2, 'Same', 'same', CASE WHEN value LIKE '%3' THEN NULL ELSE 5.0 END,
             value, ?3, FALSE, FALSE, FALSE, FALSE, FALSE, FALSE, FALSE
           FROM json_each(?1)"#,
    )
    .bind(serde_json::to_string(&ids).expect("ids"))
    .bind(type_name(BaseItemKind::Movie))
    .bind(&library.id)
    .execute(db.writer())
    .await
    .expect("seed");
    // Only a user's list is grouped.
    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xA00)).await;
    let user = Some(Arc::new(user));
    let repository = repo(&db);
    let by_name = vec![(ItemSortBy::SortName, SortOrder::Ascending)];
    let by_rating = vec![(ItemSortBy::CommunityRating, SortOrder::Descending)];
    for (user, order_by) in [
        (None, by_name.clone()),
        (None, by_rating.clone()),
        (user.clone(), by_name),
        (user, by_rating),
    ] {
        let mut seen = std::collections::HashSet::new();
        for start in (0..ROWS).step_by(PAGE) {
            let page = repository
                .get_items(&InternalItemsQuery {
                    user: user.clone(),
                    recursive: true,
                    include_item_types: vec![BaseItemKind::Movie],
                    order_by: order_by.clone(),
                    start_index: i32::try_from(start).ok(),
                    limit: i32::try_from(PAGE).ok(),
                    enable_total_record_count: true,
                    ..Default::default()
                })
                .await
                .expect("page");
            assert_eq!(page.total_record_count, 20_001);
            assert_eq!(page.items.len(), PAGE.min(ROWS - start), "{order_by:?}");
            for row in page.items {
                assert!(seen.insert(row.id.clone()), "{} came twice", row.id);
            }
        }
        assert_eq!(seen.len(), ROWS, "{order_by:?}");
    }
}

/// The versions of a film are its version menu, in the order their rows were
/// added. An edit of one must not move it to the end, as it does on PostgreSQL
/// for a statement that names no order.
#[tokio::test]
async fn an_edited_version_keeps_its_place() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    // Added from the highest id to the lowest, so sorting by id fails the test.
    let films = [Uuid::from_u128(0xB_0900), Uuid::from_u128(0xB_0800)];
    let versions = films.map(|film| [3, 2, 1].map(|n| Uuid::from_u128(film.as_u128() + n)));
    let mut rows = Vec::new();
    for (film, versions) in films.iter().zip(&versions) {
        rows.push(item(*film, BaseItemKind::Movie, "Film"));
        for id in versions {
            let mut row = item(*id, BaseItemKind::Movie, "Film");
            row.primary_version_id = Some(ferrofin_db::store::guid_to_db(*film));
            rows.push(row);
        }
    }
    for row in &mut rows {
        row.id = row.id.to_uppercase();
    }
    persist.save_items(&rows).await.expect("save");

    let ids = |rows: &[BaseItemEntity]| -> Vec<Uuid> {
        rows.iter()
            .map(|row| Uuid::parse_str(&row.id).expect("id"))
            .collect()
    };
    for edited in [None, Some(versions[0][0]), Some(versions[1][1])] {
        if let Some(id) = edited {
            // An indexed column: PostgreSQL then gives the row new index entries.
            sql::query(r#"UPDATE "BaseItems" SET "SortName" = 'edited' WHERE "Id" = ?"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .execute(db.writer())
                .await
                .expect("edit");
        }
        let batch = repository
            .get_items_by_primary_version_batch(&films)
            .await
            .expect("batch");
        let flagged = repository
            .get_items_by_primary_version_batch_flagged(&films)
            .await
            .expect("flagged batch");
        let read = DbVersionReader(&db).rows_by_primary(&films).await;
        let read = read.expect("version reader");
        for (film, versions) in films.iter().zip(&versions) {
            let one = repository
                .get_items_by_primary_version(*film)
                .await
                .expect("versions");
            assert_eq!(ids(&one), versions, "after {edited:?}");
            assert_eq!(ids(&batch[film]), versions, "batch, after {edited:?}");
            assert_eq!(ids(&read[film]), versions, "reader, after {edited:?}");
            let flagged: Vec<_> = flagged[film].iter().map(|(row, _)| row.clone()).collect();
            assert_eq!(ids(&flagged), versions, "flagged, after {edited:?}");
            let mut merged = *versions;
            merged.sort_unstable();
            assert_eq!(
                repository
                    .get_merged_version_ids(*film)
                    .await
                    .expect("merged"),
                merged,
                "merged ids, after {edited:?}"
            );
        }
    }
}

/// The order the version reads name is the one SQLite read them in already: it
/// plans them as it does without.
#[tokio::test]
async fn the_order_of_the_version_reads_changes_no_plan() {
    sql_statements::record_statements();
    let db = sqlite_db().await;
    let repository = repo(&db);
    let films = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let ((), statements) = sql_statements::statements_of(async {
        let _ = repository.get_items_by_primary_version(films[0]).await;
        let _ = repository.get_items_by_primary_version_batch(&films).await;
        let _ = repository
            .get_items_by_primary_version_batch_flagged(&films)
            .await;
        let _ = DbVersionReader(&db).rows_by_primary(&films).await;
        let _ = DbVersionReader(&db).rows_by_id(&films).await;
    })
    .await;
    assert_eq!(statements.len(), 5, "{statements:#?}");
    for statement in statements {
        // The summary, when it is cut short, then the whole statement.
        let ordered = statement.rsplit("\n\n").next().unwrap().trim();
        let unordered = &ordered[..ordered.rfind("ORDER BY").expect("an order")];
        assert_eq!(
            plan(&db, ordered).await,
            plan(&db, unordered).await,
            "{ordered}"
        );
    }
}

#[tokio::test]
async fn counts_group_by_kind() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let counts = FerrofinItemCountService::new(db.clone());
    persist
        .save_items(&[
            item(Uuid::from_u128(0x601), BaseItemKind::Movie, "M1"),
            item(Uuid::from_u128(0x602), BaseItemKind::Movie, "M2"),
            item(Uuid::from_u128(0x603), BaseItemKind::Series, "S1"),
            item(Uuid::from_u128(0x604), BaseItemKind::Episode, "E1"),
        ])
        .await
        .expect("save");

    let all = InternalItemsQuery::default();
    assert_eq!(counts.get_count(&all).await.expect("count"), 4);

    let by_kind = counts.get_item_counts(&all).await.expect("item counts");
    assert_eq!(by_kind.movie_count, 2);
    assert_eq!(by_kind.series_count, 1);
    assert_eq!(by_kind.episode_count, 1);
    // Jellyfin 12's ItemCount is the grand total, the same 4 get_count returns.
    assert_eq!(by_kind.item_count, 4);
}

#[tokio::test]
async fn delete_removes_rows_but_not_placeholder() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let id = Uuid::from_u128(0x2002);
    persist
        .save_items(&[item(id, BaseItemKind::Movie, "Doomed")])
        .await
        .expect("save");
    assert!(repository.item_exists(id).await.expect("exists"));

    // Deleting the placeholder id is a no-op; deleting a real id removes it.
    let placeholder = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    persist
        .delete_items(&[placeholder, id])
        .await
        .expect("delete");
    assert!(!repository.item_exists(id).await.expect("exists"));
    assert!(repository.item_exists(placeholder).await.expect("exists"));
}

#[tokio::test]
async fn item_ids_query_returns_only_ids() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let a = Uuid::from_u128(0xA);
    let b = Uuid::from_u128(0xB);
    persist
        .save_items(&[
            item(a, BaseItemKind::Movie, "Alpha"),
            item(b, BaseItemKind::Movie, "Beta"),
        ])
        .await
        .expect("save");

    let ids = repository
        .get_item_ids(&InternalItemsQuery::default())
        .await
        .expect("ids");
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&a) && ids.contains(&b));
}

#[tokio::test]
async fn has_subtitles_filters_on_stream_rows() {
    use ferrofin_core::FerrofinMediaStreamRepository;
    use ferrofin_db::entities::base_items::MediaStreamInfoEntity;
    use ferrofin_traits::persistence::MediaStreamRepository;

    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let subbed = Uuid::from_u128(0x601);
    let bare = Uuid::from_u128(0x602);
    persist
        .save_items(&[
            item(subbed, BaseItemKind::Movie, "Subbed"),
            item(bare, BaseItemKind::Movie, "Bare"),
        ])
        .await
        .expect("save");
    let streams = FerrofinMediaStreamRepository::new(db.clone());
    streams
        .save_media_streams(
            subbed,
            &[MediaStreamInfoEntity {
                item_id: subbed.to_string(),
                stream_index: 0,
                stream_type: 2, // Subtitle
                ..MediaStreamInfoEntity::default()
            }],
        )
        .await
        .expect("save streams");

    let with_subs = repository
        .get_item_list(&InternalItemsQuery {
            has_subtitles: Some(true),
            ..Default::default()
        })
        .await
        .expect("query");
    assert_eq!(with_subs.len(), 1);
    assert_eq!(with_subs[0].name.as_deref(), Some("Subbed"));

    let without = repository
        .get_item_list(&InternalItemsQuery {
            has_subtitles: Some(false),
            ..Default::default()
        })
        .await
        .expect("query");
    assert_eq!(without.len(), 1);
    assert_eq!(without[0].name.as_deref(), Some("Bare"));

    // The ids-only helper backing the DTO builder's HasSubtitles agrees.
    let flagged = streams
        .get_item_ids_with_subtitles(&[subbed, bare])
        .await
        .expect("flags");
    assert_eq!(flagged, vec![subbed]);
}

#[tokio::test]
async fn video_type_and_3d_filters_match_data_blob() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let bluray = Uuid::from_u128(0x701);
    let plain = Uuid::from_u128(0x702);
    let mut bluray_row = item(bluray, BaseItemKind::Movie, "Disc");
    bluray_row.data = Some(r#"{"VideoType":"BluRay","Video3DFormat":"HalfSideBySide"}"#.to_owned());
    let mut plain_row = item(plain, BaseItemKind::Movie, "File");
    plain_row.data = Some(r#"{"VideoType":"VideoFile"}"#.to_owned());
    persist
        .save_items(&[bluray_row, plain_row])
        .await
        .expect("save");

    let discs = repository
        .get_item_list(&InternalItemsQuery {
            video_types: vec![ferrofin_model::entities::VideoType::BluRay],
            ..Default::default()
        })
        .await
        .expect("query");
    assert_eq!(discs.len(), 1);
    assert_eq!(discs[0].name.as_deref(), Some("Disc"));

    let three_d = repository
        .get_item_list(&InternalItemsQuery {
            is_3d: Some(true),
            ..Default::default()
        })
        .await
        .expect("query");
    assert_eq!(three_d.len(), 1);
    assert_eq!(three_d[0].name.as_deref(), Some("Disc"));

    let flat = repository
        .get_item_list(&InternalItemsQuery {
            is_3d: Some(false),
            ..Default::default()
        })
        .await
        .expect("query");
    assert_eq!(flat.len(), 1);
    assert_eq!(flat[0].name.as_deref(), Some("File"));
}

#[tokio::test]
async fn linked_child_ancestor_filter_finds_collections_of_a_library() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let library = Uuid::from_u128(0x11B);
    let movie = Uuid::from_u128(0x801);
    let in_lib_set = Uuid::from_u128(0x802);
    let foreign_set = Uuid::from_u128(0x803);
    // Production ids are stored UPPERCASE-hyphenated (`guid_to_db`), and the
    // ancestor predicates bind that form — seed the same casing end to end.
    let upper = |row: ferrofin_db::entities::base_items::BaseItemEntity| {
        let mut row = row;
        row.id = row.id.to_uppercase();
        row
    };
    persist
        .save_items(&[
            upper(item(library, BaseItemKind::CollectionFolder, "Movies")),
            upper(item(movie, BaseItemKind::Movie, "Heat")),
            upper(item(in_lib_set, BaseItemKind::BoxSet, "Crime Films")),
            upper(item(foreign_set, BaseItemKind::BoxSet, "Empty Elsewhere")),
        ])
        .await
        .expect("save");
    // The movie descends from the library; the in-library box set links it.
    sql::query(r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?1, ?2)"#)
        .bind(movie.to_string().to_uppercase())
        .bind(library.to_string().to_uppercase())
        .execute(db.writer())
        .await
        .expect("ancestor");
    sql::query(
        r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
                   VALUES (?1, (SELECT COALESCE(MAX("SortOrder"), -1) + 1 FROM "LinkedChildren" WHERE "ParentId" = ?1), ?2, 0)"#,
    )
    .bind(in_lib_set.to_string().to_uppercase())
    .bind(movie.to_string().to_uppercase())
    .execute(db.writer())
    .await
    .expect("link");

    // The Collections-tab query: box sets whose linked children descend from
    // the library — the re-rooted form of `parentId=<library>` (a box set
    // never lives under the library itself).
    let rows = repository
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::BoxSet],
            linked_child_ancestor_ids: vec![library],
            recursive: true,
            ..Default::default()
        })
        .await
        .expect("query");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name.as_deref(), Some("Crime Films"));
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one user and library, every play-state order
async fn user_data_sorts_order_by_play_state() {
    use ferrofin_db::entities::users::UserEntity;
    use ferrofin_model::dto::SortOrder;
    use ferrofin_model::live_tv::ItemSortBy;

    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let user_id = Uuid::from_u128(0x9);
    let often = Uuid::from_u128(0x901);
    let rarely = Uuid::from_u128(0x902);
    // A query naming no scope is confined to the user's libraries (C#
    // `AddUserToQuery`), so these need a library above them — as every scanned
    // item on a real server has.
    let library = Uuid::from_u128(0x900);
    let mut library_row = item(library, BaseItemKind::CollectionFolder, "Library");
    library_row.id = library_row.id.to_uppercase();
    let mut often_row = item(often, BaseItemKind::Movie, "Often");
    often_row.id = often_row.id.to_uppercase();
    often_row.top_parent_id = Some(library.to_string().to_uppercase());
    let mut rarely_row = item(rarely, BaseItemKind::Movie, "Rarely");
    rarely_row.id = rarely_row.id.to_uppercase();
    rarely_row.top_parent_id = Some(library.to_string().to_uppercase());
    persist
        .save_items(&[library_row, often_row, rarely_row])
        .await
        .expect("save");
    // Seed the user + play state directly (this file's fixtures are raw rows;
    // the column list mirrors test_support::seed_user).
    sql::query(
        r#"INSERT INTO "Users"
           ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
            "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
            "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
            "MaxActiveSessions", "MustUpdatePassword",
            "PasswordResetProviderId", "PlayDefaultAudioTrack",
            "RememberAudioSelections", "RememberSubtitleSelections",
            "RowVersion", "SubtitleMode", "SyncPlayAccess", "Username", "NormalizedUsername")
           VALUES (?1, '', 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, '', 1, 1, 1, 0, 0, 0, 'bob', 'BOB')"#,
    )
    .bind(user_id.to_string().to_uppercase())
    .execute(db.writer())
    .await
    .expect("seed user");
    // …and the permission `create_user` grants, without which the user can see
    // no library at all.
    sql::query(
        r#"INSERT INTO "Permissions" ("Kind", "RowVersion", "UserId", "Value")
           VALUES (?1, 1, ?2, 1)"#,
    )
    .bind(i32::from(
        ferrofin_db::enums::PermissionKind::EnableAllFolders,
    ))
    .bind(user_id.to_string().to_uppercase())
    .execute(db.writer())
    .await
    .expect("grant library access");
    for (item_id, count, date) in [
        (often, 9_i64, "2026-08-10 00:00:00.0000000"),
        (rarely, 1, "2026-01-01 00:00:00.0000000"),
    ] {
        sql::query(
            r#"INSERT INTO "UserData"
               ("ItemId","UserId","CustomDataKey","IsFavorite","LastPlayedDate",
                "PlayCount","PlaybackPositionTicks","Played")
               VALUES (?1,?2,?3,0,?4,?5,0,1)"#,
        )
        .bind(item_id.to_string().to_uppercase())
        .bind(user_id.to_string().to_uppercase())
        .bind(item_id.to_string())
        .bind(date)
        .bind(count)
        .execute(db.writer())
        .await
        .expect("user data");
    }

    let user: UserEntity = sql::query_as(r#"SELECT * FROM "Users" WHERE "Id" = ?1"#)
        .bind(user_id.to_string().to_uppercase())
        .fetch_one(db.pool())
        .await
        .expect("read user");
    for sort in [ItemSortBy::PlayCount, ItemSortBy::DatePlayed] {
        let rows = repository
            .get_item_list(&InternalItemsQuery {
                user: Some(Arc::new(user.clone())),
                order_by: vec![(sort, SortOrder::Descending)],
                ..Default::default()
            })
            .await
            .expect("query");
        let names: Vec<_> = rows.iter().filter_map(|r| r.name.as_deref()).collect();
        assert_eq!(names, ["Often", "Rarely"], "sort {sort:?}");
    }

    // An item the user has no row for is not played: it ties with one whose row
    // says unplayed (here by name) rather than sorting ahead of it as a NULL
    // would — measured against Jellyfin 12.2.
    let mut maybe = item(Uuid::from_u128(0x903), BaseItemKind::Movie, "Maybe");
    maybe.id = maybe.id.to_uppercase();
    maybe.top_parent_id = Some(library.to_string().to_uppercase());
    let mut never = item(Uuid::from_u128(0x904), BaseItemKind::Movie, "Never");
    never.id = never.id.to_uppercase();
    never.top_parent_id = Some(library.to_string().to_uppercase());
    persist.save_items(&[maybe, never]).await.expect("save");
    sql::query(
        r#"INSERT INTO "UserData"
           ("ItemId","UserId","CustomDataKey","IsFavorite","PlayCount","PlaybackPositionTicks","Played")
           VALUES (?1,?2,?3,0,0,0,0)"#,
    )
    .bind(Uuid::from_u128(0x903).to_string().to_uppercase())
    .bind(user_id.to_string().to_uppercase())
    .bind(Uuid::from_u128(0x903).to_string())
    .execute(db.writer())
    .await
    .expect("an unplayed row");
    for (sort, direction, expected) in [
        (
            ItemSortBy::IsPlayed,
            SortOrder::Ascending,
            ["Maybe", "Never", "Often", "Rarely"],
        ),
        (
            ItemSortBy::IsPlayed,
            SortOrder::Descending,
            ["Often", "Rarely", "Maybe", "Never"],
        ),
        (
            ItemSortBy::IsUnplayed,
            SortOrder::Ascending,
            ["Often", "Rarely", "Maybe", "Never"],
        ),
    ] {
        let rows = repository
            .get_item_list(&InternalItemsQuery {
                user: Some(Arc::new(user.clone())),
                include_item_types: vec![BaseItemKind::Movie],
                order_by: vec![(sort, direction)],
                ..Default::default()
            })
            .await
            .expect("query");
        let names: Vec<_> = rows.iter().filter_map(|r| r.name.as_deref()).collect();
        assert_eq!(names, expected, "{sort:?} {direction:?}");
    }
}

#[tokio::test]
async fn premiere_date_sort_falls_back_to_production_year() {
    use ferrofin_model::dto::SortOrder;
    use ferrofin_model::live_tv::ItemSortBy;

    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    // No PremiereDate anywhere — only filename-derived years.
    let mut newer = item(Uuid::from_u128(0xB01), BaseItemKind::Movie, "Newer");
    newer.production_year = Some(2020);
    let mut older = item(Uuid::from_u128(0xB02), BaseItemKind::Movie, "Older");
    older.production_year = Some(1999);
    persist.save_items(&[newer, older]).await.expect("save");

    let rows = repository
        .get_item_list(&InternalItemsQuery {
            order_by: vec![(ItemSortBy::PremiereDate, SortOrder::Descending)],
            ..Default::default()
        })
        .await
        .expect("query");
    let names: Vec<_> = rows.iter().filter_map(|r| r.name.as_deref()).collect();
    assert_eq!(names, ["Newer", "Older"]);
}

/// A query sorted by `AiredEpisodeOrder` orders by `SortName`, as upstream's
/// SQL does: `OrderMapper.MapOrderByField` has no arm for the key, and
/// `ApplyOrder` adds the final `SortName`. The aired-order comparer belongs to
/// the in-memory sorts only, so seasons and other items are not pushed to the
/// front and specials not to the back.
#[tokio::test]
async fn aired_episode_order_query_sorts_by_sort_name() {
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        let db = test_db().await;
        let persist = FerrofinItemPersistenceService::new(db.clone());
        let repository = repo(&db);
        let row = |id: u128, kind: BaseItemKind, name: &str, sort_name: &str| {
            let mut row = item(Uuid::from_u128(id), kind, name);
            row.sort_name = Some(sort_name.to_owned());
            row
        };
        let mut episode = row(0xD02, BaseItemKind::Episode, "b", "001 - 0002 - b");
        episode.parent_index_number = Some(1);
        episode.index_number = Some(2);
        let mut special = row(0xD03, BaseItemKind::Episode, "s", "000 - 0001 - s");
        special.parent_index_number = Some(0);
        special.index_number = Some(1);
        let mut season = row(0xD04, BaseItemKind::Season, "Season 1", "0001");
        season.index_number = Some(1);
        persist
            .save_items(&[
                row(0xD01, BaseItemKind::Movie, "alpha", "alpha"),
                episode,
                special,
                season,
            ])
            .await
            .expect("save");

        for (order, expected) in [
            (SortOrder::Ascending, ["s", "Season 1", "b", "alpha"]),
            (SortOrder::Descending, ["alpha", "b", "Season 1", "s"]),
        ] {
            let rows = repository
                .get_item_list(&InternalItemsQuery {
                    order_by: vec![(ItemSortBy::AiredEpisodeOrder, order)],
                    ..Default::default()
                })
                .await
                .expect("query");
            let names: Vec<_> = rows.iter().filter_map(|r| r.name.as_deref()).collect();
            assert_eq!(names, expected, "sortBy=AiredEpisodeOrder {order:?}");
        }
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn paged_user_data_sort_with_total_count_works() {
    use ferrofin_db::entities::users::UserEntity;
    use ferrofin_model::dto::SortOrder;
    use ferrofin_model::live_tv::ItemSortBy;
    // The EXACT shape the Movies grid sends for a "Play Count" sort: paged,
    // total-count enabled, multi-key SortBy=PlayCount,SortName,ProductionYear,
    // recursive under a parent, user attached.
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let user_id = Uuid::from_u128(0x9);
    sql::query(
        r#"INSERT INTO "Users"
           ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
            "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
            "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
            "MaxActiveSessions", "MustUpdatePassword",
            "PasswordResetProviderId", "PlayDefaultAudioTrack",
            "RememberAudioSelections", "RememberSubtitleSelections",
            "RowVersion", "SubtitleMode", "SyncPlayAccess", "Username", "NormalizedUsername")
           VALUES (?1, '', 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, '', 1, 1, 1, 0, 0, 0, 'bob', 'BOB')"#,
    )
    .bind(user_id.to_string().to_uppercase())
    .execute(db.writer())
    .await
    .expect("seed user");

    let library = Uuid::from_u128(0xC1B);
    let movie = Uuid::from_u128(0xC01);
    let mut lib_row = item(library, BaseItemKind::CollectionFolder, "Movies");
    lib_row.id = lib_row.id.to_uppercase();
    let mut movie_row = item(movie, BaseItemKind::Movie, "Heat");
    movie_row.id = movie_row.id.to_uppercase();
    movie_row.parent_id = Some(library.to_string().to_uppercase());
    movie_row.top_parent_id.clone_from(&movie_row.parent_id);
    persist
        .save_items(&[lib_row, movie_row])
        .await
        .expect("save");
    sql::query(r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?1, ?2)"#)
        .bind(movie.to_string().to_uppercase())
        .bind(library.to_string().to_uppercase())
        .execute(db.writer())
        .await
        .expect("ancestor");

    let user: UserEntity = sql::query_as(r#"SELECT * FROM "Users" WHERE "Id" = ?1"#)
        .bind(user_id.to_string().to_uppercase())
        .fetch_one(db.pool())
        .await
        .expect("user");
    for sort in [
        ItemSortBy::PlayCount,
        ItemSortBy::DatePlayed,
        ItemSortBy::SeriesDatePlayed,
    ] {
        let result = repository
            .get_items(&InternalItemsQuery {
                user: Some(Arc::new(user.clone())),
                parent_id: library,
                recursive: true,
                include_item_types: vec![BaseItemKind::Movie],
                order_by: vec![
                    (sort, SortOrder::Descending),
                    (ItemSortBy::SortName, SortOrder::Ascending),
                    (ItemSortBy::ProductionYear, SortOrder::Ascending),
                ],
                start_index: Some(0),
                limit: Some(100),
                enable_total_record_count: true,
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| panic!("sort {sort:?} failed: {e}"));
        assert_eq!(result.total_record_count, 1, "sort {sort:?}");
    }
}

#[tokio::test]
async fn child_counts_exclude_merged_alternate_versions() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let counts = FerrofinItemCountService::new(db.clone());
    let season = Uuid::from_u128(0xD01);
    let primary = Uuid::from_u128(0xD02);
    let alternate = Uuid::from_u128(0xD03);
    let mut season_row = item(season, BaseItemKind::Season, "Season 1");
    season_row.id = season_row.id.to_uppercase();
    // Episodes filed under their season carry its id, as both scanners set it
    // (`Episode.FindSeasonId`); one without stores the zero GUID, which no
    // child count includes (`ItemCountService.cs:499,509`).
    let mut primary_row = item(primary, BaseItemKind::Episode, "Pilot");
    primary_row.id = primary_row.id.to_uppercase();
    primary_row.parent_id = Some(season.to_string().to_uppercase());
    primary_row.season_id = primary_row.parent_id.clone();
    let mut alternate_row = item(alternate, BaseItemKind::Episode, "Pilot");
    alternate_row.id = alternate_row.id.to_uppercase();
    alternate_row.parent_id = Some(season.to_string().to_uppercase());
    alternate_row.season_id = alternate_row.parent_id.clone();
    // The merge-versions link: the duplicate points at its primary.
    alternate_row.primary_version_id = Some(primary.to_string().to_uppercase());
    persist
        .save_items(&[season_row, primary_row, alternate_row])
        .await
        .expect("save");

    let out = counts
        .get_child_count_batch(&[season], None)
        .await
        .expect("counts");
    assert_eq!(
        out.get(&season).copied(),
        Some(1),
        "a merged duplicate must not inflate the episode count"
    );
}

/// An explicit `sortBy=SortName` must break `SortName` ties on `Name`, the way
/// upstream's `ApplyOrder` does:
///
/// ```csharp
/// if (firstOrdering.OrderBy is ItemSortBy.Default or ItemSortBy.SortName)
/// {
///     orderedQuery = firstOrdering.SortOrder is SortOrder.Ascending
///         ? orderedQuery.ThenBy(e => e.Name)
///         : orderedQuery.ThenByDescending(e => e.Name);
/// }
/// ```
///
/// (`ItemSortBy.Default` is filtered out of `orderBy` before that branch, so it
/// fires exactly when the caller asked for `SortName`.)
///
/// Without the tiebreaker the tied rows come back in whatever order the storage
/// engine's sort produced, i.e. insertion order — which on a real library is
/// most of the page: every Person/Studio/Genre row shares the same (null)
/// `SortName`, so the whole by-name half of a mixed browse ties.
#[tokio::test]
async fn explicit_sort_name_breaks_ties_on_name() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);

    // Same SortName, inserted in an order that is neither their Name order nor
    // its reverse — so a missing tiebreaker (which leaves the rows in the
    // storage engine's own order) cannot accidentally look alphabetical.
    //
    // The *descending* assertion below is the load-bearing one: an ascending
    // `SortName` sort is served by `FerrofinIX_BaseItems_SortName_Name`, whose
    // second column is `Name`, so ascending comes back alphabetical even when
    // the SQL forgets to ask for it. Descending is pinned to a real sort
    // (`SORT_PLAN_PIN`), so only the SQL can order it.
    let mut rows = Vec::new();
    for (n, name) in [(0x50u128, "Mike"), (0x51, "Zulu"), (0x52, "Alpha")] {
        let mut row = item(Uuid::from_u128(n), BaseItemKind::Movie, name);
        row.sort_name = Some("tie".to_owned());
        rows.push(row);
    }
    persist.save_items(&rows).await.expect("save");

    let ascending = InternalItemsQuery {
        order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
        ..Default::default()
    };
    let names: Vec<_> = repository
        .get_item_list(&ascending)
        .await
        .expect("list")
        .iter()
        .filter_map(|r| r.name.clone())
        .collect();
    assert_eq!(
        names,
        vec!["Alpha", "Mike", "Zulu"],
        "ties on SortName must fall back to Name ascending"
    );

    let descending = InternalItemsQuery {
        order_by: vec![(ItemSortBy::SortName, SortOrder::Descending)],
        ..Default::default()
    };
    let names: Vec<_> = repository
        .get_item_list(&descending)
        .await
        .expect("list")
        .iter()
        .filter_map(|r| r.name.clone())
        .collect();
    assert_eq!(
        names,
        vec!["Zulu", "Mike", "Alpha"],
        "a descending SortName sort takes ThenByDescending(Name)"
    );
}

/// `FerrofinIX_BaseItems_SortName_Name` (migration 0018) must serve the
/// ascending `(SortName, Name)` browse as an ordered index walk — not a table
/// scan into a sorter — and must NOT be allowed to serve the two orderings
/// whose tie order it would change (see `SORT_PLAN_PIN` in `translate_query`).
///
/// This asserts the *plan*, because the plan is the whole point: the rows come
/// back identical either way, so a lost index would be invisible to every other
/// test in this file while the query silently went back to O(library).
#[tokio::test]
async fn sort_name_browse_uses_the_index_and_the_pinned_shapes_do_not() {
    const INDEX: &str = "FerrofinIX_BaseItems_SortName_Name";

    let db = sqlite_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    persist
        .save_items(&[item(Uuid::from_u128(0x70), BaseItemKind::Movie, "Solaris")])
        .await
        .expect("save");

    let indexed = plan(
        &db,
        r#"SELECT bi.* FROM "BaseItems" AS bi ORDER BY bi."SortName" ASC, bi."Name" ASC LIMIT 100"#,
    )
    .await;
    assert!(
        indexed.contains(INDEX) && !indexed.contains("TEMP B-TREE"),
        "the ascending (SortName, Name) browse must walk {INDEX}, got: {indexed}"
    );

    for sql in [
        // Descending: the index walked backwards reverses ties.
        r#"SELECT bi.* FROM "BaseItems" AS bi ORDER BY +bi."SortName" DESC, bi."Name" DESC LIMIT 100"#,
        // No tiebreaker (the no-`sortBy` default): SortName alone is not a
        // total order, and the index would reorder every tied row.
        r#"SELECT bi.* FROM "BaseItems" AS bi ORDER BY +bi."SortName" LIMIT 100"#,
    ] {
        let pinned = plan(&db, sql).await;
        assert!(
            !pinned.contains(INDEX) && pinned.contains("TEMP B-TREE"),
            "the pinned ordering must keep its sort, got: {pinned}\n  for: {sql}"
        );
    }
}

/// Since the 12.0 schema (migration 0032) no index leads with `Id` and `Type`
/// together, and a lone `Type` equality ties with the `Id` primary key in the
/// planner's costing — and wins, turning an id-list lookup into a scan of every
/// row of that type. Each id-list query therefore writes the type column as
/// `+"Type"`; this pins the plans so a dropped `+` shows up here rather than as
/// a +60 % p50 on `detail:similar` in the benchmark.
#[tokio::test]
async fn id_list_queries_are_driven_by_the_primary_key_not_the_type_index() {
    const PK: &str = "sqlite_autoindex_BaseItems_1 (Id=?)";

    let db = sqlite_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    persist
        .save_items(&[item(Uuid::from_u128(0x71), BaseItemKind::Movie, "Stalker")])
        .await
        .expect("save");

    // The unpinned shape is the trap: the same statement takes a Type index.
    let trap = plan(
        &db,
        r#"SELECT "Id", "Data" FROM "BaseItems" WHERE "Data" IS NOT NULL AND "Type" = ? AND "Id" IN (?, ?, ?)"#,
    )
    .await;
    assert!(
        trap.contains("(Type=?)") && !trap.contains(PK),
        "the pin exists because the planner prefers the Type index here, got: {trap}"
    );

    for sql in [
        // item_repository::physical_folders_by_view
        r#"SELECT "Id", "Data" FROM "BaseItems" WHERE "Data" IS NOT NULL AND +"Type" = ? AND "Id" IN (?, ?, ?)"#,
        // item_repository::retrieve_items (the scan's stored-row pre-read)
        r#"SELECT * FROM "BaseItems" WHERE "Id" IN (?, ?, ?)"#,
        // translate_query::append_type_filters with an `Ids` list
        r#"SELECT bi.* FROM "BaseItems" AS bi WHERE bi."Id" IN (?, ?, ?) AND +bi."Type" IN (?) AND bi."PrimaryVersionId" IS NULL ORDER BY bi."SortName""#,
        // similar_items_repository: the scored candidate set joins through the key
        r#"SELECT bi.* FROM (SELECT ivm2."ItemId" AS id, COUNT(*) AS score FROM "ItemValuesMap" ivm0 JOIN "ItemValuesMap" ivm2 ON ivm2."ItemValueId" = ivm0."ItemValueId" WHERE ivm0."ItemId" = ?1 GROUP BY ivm2."ItemId") s JOIN "BaseItems" bi ON bi."Id" = s.id WHERE +bi."Type" IN (?2, ?3) AND bi."Id" NOT IN (?4) ORDER BY s.score DESC, bi."SortName" ASC, bi."Id" ASC LIMIT ?5"#,
    ] {
        let pinned = plan(&db, sql).await;
        assert!(
            pinned.contains(PK) && !pinned.contains("AUTOMATIC") && !pinned.contains("(Type=?)"),
            "an id-list query must be driven by the primary key, got: {pinned}\n  for: {sql}"
        );
    }
}

/// 12.1 `ApplyAlternateVersionFiltering`: a version is hidden only while its
/// primary exists in the same library. A version whose primary row is gone,
/// or lives in another library, is an item of its own again (12.0 hid every
/// row with a `PrimaryVersionId`; on the owner's library that was 144
/// episodes that Jellyfin 12.1 lists and 12.0 did not).
#[tokio::test]
async fn a_version_is_hidden_only_behind_a_primary_in_the_same_library() {
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let (lib_a, lib_b) = (Uuid::from_u128(0xA), Uuid::from_u128(0xB));
    let mut primary = item(Uuid::from_u128(0x81), BaseItemKind::Movie, "Primary");
    primary.top_parent_id = Some(lib_a.to_string());
    let mut same_library = item(Uuid::from_u128(0x82), BaseItemKind::Movie, "Hidden version");
    same_library.top_parent_id = Some(lib_a.to_string());
    same_library.primary_version_id = Some(primary.id.clone());
    let mut other_library = item(Uuid::from_u128(0x83), BaseItemKind::Movie, "Moved version");
    other_library.top_parent_id = Some(lib_b.to_string());
    other_library.primary_version_id = Some(primary.id.clone());
    let mut orphan = item(Uuid::from_u128(0x84), BaseItemKind::Movie, "Orphan version");
    orphan.top_parent_id = Some(lib_a.to_string());
    orphan.primary_version_id = Some(Uuid::from_u128(0x99).to_string());
    persist
        .save_items(&[primary, same_library, other_library, orphan])
        .await
        .expect("save");

    let mut names: Vec<String> = repo(&db)
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie],
            ..InternalItemsQuery::default()
        })
        .await
        .expect("query")
        .into_iter()
        .filter_map(|row| row.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["Moved version", "Orphan version", "Primary"],
        "only the version behind a same-library primary is hidden"
    );
}

/// A collection created the way a user creates one stays visible to that user.
///
/// A query naming no scope is confined to the user's libraries (C#
/// `AddUserToQuery`). Before `create_collection` put the box set in a
/// "Collections" library, it had no parent and no top parent, so scoping the
/// query made every collection a user had ever made disappear from `/Items`.
#[tokio::test]
async fn a_created_collection_survives_an_unscoped_user_query() {
    use ferrofin_traits::collections::{CollectionCreationOptions, CollectionManager};

    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);

    // One scanned movie in a library, as a real server has.
    let library = Uuid::from_u128(0xAB01);
    let movie = Uuid::from_u128(0xAB02);
    let mut library_row = item(library, BaseItemKind::CollectionFolder, "Library");
    library_row.id = library_row.id.to_uppercase();
    let mut movie_row = item(movie, BaseItemKind::Movie, "A Movie");
    movie_row.id = movie_row.id.to_uppercase();
    movie_row.top_parent_id = Some(library.to_string().to_uppercase());
    persist
        .save_items(&[library_row, movie_row])
        .await
        .expect("save");

    // …and a collection made through the real manager, with a real
    // Collections library to make.
    let tmp = tempfile::tempdir().expect("tempdir");
    let collections = collection_manager_over(&db, tmp.path()).await;
    collections
        .create_collection(&CollectionCreationOptions {
            name: "My Collection".to_owned(),
            ..Default::default()
        })
        .await
        .expect("create collection");

    let user = seed_user_who_sees_everything(&db, Uuid::from_u128(0xABCD)).await;
    let rows = repository
        .get_item_list(&InternalItemsQuery {
            user: Some(Arc::new(user)),
            recursive: true,
            ..Default::default()
        })
        .await
        .expect("query");
    let names: Vec<&str> = rows.iter().filter_map(|r| r.name.as_deref()).collect();
    assert!(
        names.contains(&"My Collection"),
        "a user-created collection must still be listed, got {names:?}"
    );
    assert!(
        names.contains(&"A Movie"),
        "and so must the library's items"
    );

    // …and it went into the *Collections* container, not into whichever media
    // library happened to sort first. A media library already exists above, so
    // a by-type match would have filed it under "Library".
    let boxset = rows
        .iter()
        .find(|r| r.name.as_deref() == Some("My Collection"))
        .expect("the collection row");
    let parent = boxset.parent_id.clone().expect("a collection has a parent");
    assert_ne!(
        parent,
        library.to_string().to_uppercase(),
        "a collection must not be filed into a media library"
    );
    let container: (Option<String>, Option<String>) =
        sql::query_as(r#"SELECT "Name", "Path" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&parent)
            .fetch_one(db.pool())
            .await
            .expect("container row");
    assert_eq!(container.0.as_deref(), Some("collections"));
    assert!(
        container.1.is_some_and(|p| p.ends_with("/collections")),
        "the container is the folder under the data directory"
    );
}

/// Seeds a user with the one permission that decides whether they can see any
/// library at all — a missing `Permissions` row reads as `false`, which makes a
/// bare fixture user maximally restricted rather than minimal.
async fn seed_user_who_sees_everything(
    db: &ferrofin_db::Database,
    id: Uuid,
) -> ferrofin_db::entities::users::UserEntity {
    let key = id.to_string().to_uppercase();
    sql::query(
        r#"INSERT INTO "Users"
           ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
            "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
            "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
            "MaxActiveSessions", "MustUpdatePassword",
            "PasswordResetProviderId", "PlayDefaultAudioTrack",
            "RememberAudioSelections", "RememberSubtitleSelections",
            "RowVersion", "SubtitleMode", "SyncPlayAccess", "Username", "NormalizedUsername")
           VALUES (?1, '', 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, '', 1, 1, 1, 0, 0, 0, 'bob', 'BOB')"#,
    )
    .bind(key.clone())
    .execute(db.writer())
    .await
    .expect("seed user");
    sql::query(
        r#"INSERT INTO "Permissions" ("Kind", "RowVersion", "UserId", "Value")
           VALUES (?1, 1, ?2, 1)"#,
    )
    .bind(i32::from(
        ferrofin_db::enums::PermissionKind::EnableAllFolders,
    ))
    .bind(key.clone())
    .execute(db.writer())
    .await
    .expect("grant library access");
    sql::query_as(r#"SELECT * FROM "Users" WHERE "Id" = ?1"#)
        .bind(key.clone())
        .fetch_one(db.pool())
        .await
        .expect("read user")
}

/// The real collection manager over `db`, with throwaway application paths.
async fn collection_manager_over(
    db: &ferrofin_db::Database,
    dir: &std::path::Path,
) -> ferrofin_core::FerrofinCollectionManager {
    let paths = Arc::new(ferrofin_core::FerrofinServerApplicationPaths::new(
        dir,
        dir.join("log"),
        dir.join("config"),
        dir.join("cache"),
        dir.join("web"),
    ));
    let mode = ferrofin_core::item_type_lookup::IdDerivation::from_meta(
        None,
        Some(dir.to_string_lossy().into_owned()),
    );
    ferrofin_core::AggregateFolderStore::new(
        db.clone(),
        mode.clone(),
        dir.join("root"),
        dir.join("data"),
    )
    .ensure()
    .await
    .expect("roots");
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    ferrofin_core::FerrofinCollectionManager::new(
        db.clone(),
        Arc::new(ferrofin_core::FerrofinLibraryManager::new(
            Arc::new(repo(db)),
            Arc::new(ferrofin_core::FerrofinItemCountService::new(db.clone())),
            persistence.clone(),
            Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
        )),
        Arc::new(ferrofin_core::FerrofinLinkedChildrenService::new(
            db.clone(),
        )),
        paths,
    )
    .with_virtual_folders(Arc::new(
        ferrofin_core::FerrofinVirtualFolderManager::new(dir.join("root/default"))
            .with_item_store(persistence)
            .with_id_derivation(mode),
    ))
}

/// v12.2 `BuildMaxParentalRatingFilter` (45d7760a14): a container is only as
/// visible as its Manual members, whatever rating it carries itself — the rc7
/// rule let a rated container pass on its own rating alone.
#[tokio::test]
async fn maximum_rating_gates_every_container_on_its_members() {
    use ferrofin_model::entities_media::ParentalRatingScore;
    use ferrofin_traits::persistence::LinkedChildrenService as _;
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let links = ferrofin_core::FerrofinLinkedChildrenService::new(db.clone());
    let mut child = item(Uuid::from_u128(0x990), BaseItemKind::Movie, "adult");
    child.inherited_parental_rating_value = Some(18);
    persist.save_items(&[child]).await.unwrap();
    let mut parents = Vec::new();
    for (id, name, score) in [(0x991, "rated", Some(10)), (0x992, "unrated", None)] {
        let mut parent = item(Uuid::from_u128(id), BaseItemKind::BoxSet, name);
        parent.inherited_parental_rating_value = score;
        parents.push(parent);
    }
    persist.save_items(&parents).await.unwrap();
    for parent in &parents {
        links
            .upsert_linked_child(
                Uuid::parse_str(&parent.id).unwrap(),
                Uuid::from_u128(0x990),
                0,
            )
            .await
            .unwrap();
    }
    let query = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::BoxSet],
        max_parental_rating: Some(ParentalRatingScore::new(12, None)),
        ..Default::default()
    };
    // Every member over the limit hides the rated container as well.
    let item_list = repo(&db).get_item_list(&query).await.unwrap();
    assert!(item_list.is_empty(), "{item_list:?}");
    // A member within the limit admits both.
    let mut child = item(Uuid::from_u128(0x990), BaseItemKind::Movie, "child");
    child.inherited_parental_rating_value = Some(12);
    child.inherited_parental_rating_sub_value = Some(0);
    persist.save_items(&[child]).await.unwrap();
    assert_eq!(repo(&db).get_item_list(&query).await.unwrap().len(), 2);
}

/// `OrderMapper`'s `ItemValues`-correlated keys: `Studio`, `Artist` and
/// `AlbumArtist` order by the item's first value of that type by its clean text
/// (ordinal, so `…10` precedes `…2`), an item without one first — read off a
/// Jellyfin 12.2 oracle (`REC Studio:Asc/Des`), where Ferrofin used to fall
/// back to `SortName`.
#[tokio::test]
async fn item_value_sorts_order_by_the_first_value_of_the_type() {
    use ferrofin_db::enums::ItemValueType;
    use ferrofin_model::dto::SortOrder;
    use ferrofin_model::live_tv::ItemSortBy;

    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    let mut rows = Vec::new();
    for (n, name) in ["Alpha", "Bravo", "Charlie", "Delta", "Echo"]
        .into_iter()
        .enumerate()
    {
        let mut row = item(
            Uuid::from_u128(0xA00 + n as u128),
            BaseItemKind::Movie,
            name,
        );
        row.id = row.id.to_uppercase();
        rows.push(row);
    }
    persist.save_items(&rows).await.expect("save");
    let id = |n: u128| Uuid::from_u128(0xA00 + n);
    // Alpha: Zed; Bravo: Alpha Studio 10 then Zed (the first by text wins);
    // Charlie: none; Delta: Alpha Studio 2; Echo: Beta. Artists: Alpha, Charlie
    // and Echo have one each.
    let typed = |kind: ItemValueType, value: &str| (i32::from(kind), value.to_owned());
    for (n, values) in [
        (
            0,
            vec![
                typed(ItemValueType::Studios, "Zed Studio"),
                typed(ItemValueType::Artist, "Mid Artist"),
            ],
        ),
        (
            1,
            vec![
                typed(ItemValueType::Studios, "Zed Studio"),
                typed(ItemValueType::Studios, "Alpha Studio 10"),
            ],
        ),
        (2, vec![typed(ItemValueType::Artist, "Aardvark")]),
        (3, vec![typed(ItemValueType::Studios, "Alpha Studio 2")]),
        (
            4,
            vec![
                typed(ItemValueType::Studios, "Beta Studio"),
                typed(ItemValueType::Artist, "Zulu"),
            ],
        ),
    ] {
        persist
            .save_item_values(id(n), &values)
            .await
            .expect("item values");
    }
    let order = |by: ItemSortBy, direction: SortOrder| {
        let repository = &repository;
        async move {
            repository
                .get_item_list(&InternalItemsQuery {
                    include_item_types: vec![BaseItemKind::Movie],
                    order_by: vec![(by, direction)],
                    ..Default::default()
                })
                .await
                .expect("query")
                .into_iter()
                .filter_map(|row| row.name)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        order(ItemSortBy::Studio, SortOrder::Ascending).await,
        ["Charlie", "Bravo", "Delta", "Echo", "Alpha"]
    );
    assert_eq!(
        order(ItemSortBy::Studio, SortOrder::Descending).await,
        ["Alpha", "Echo", "Delta", "Bravo", "Charlie"]
    );
    assert_eq!(
        order(ItemSortBy::Artist, SortOrder::Ascending).await,
        ["Bravo", "Delta", "Charlie", "Alpha", "Echo"],
        "no artist first, then by name (ties by SortName)"
    );
}

/// Four series in one library, each keyed `series-<name>`, with one episode
/// each. The user finished Bravo's episode last (March) and Alpha's before it
/// (January), is part-way through Charlie's, played most recently (May) but
/// not finished, and never played Delta's. Another user finished Charlie's in
/// June. `ProductionYear` runs the other way, to show it is not what orders
/// them.
async fn series_play_fixture(db: &Database) -> ferrofin_db::entities::users::UserEntity {
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let library = Uuid::from_u128(0x8300);
    let mut rows = vec![{
        let mut row = item(library, BaseItemKind::CollectionFolder, "Shows");
        row.id = row.id.to_uppercase();
        row
    }];
    let user = seed_user_who_sees_everything(db, Uuid::from_u128(0x83FF)).await;
    let other = Uuid::from_u128(0x83FE).to_string().to_uppercase();
    sql::query(
        r#"INSERT INTO "Users"
           ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
            "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
            "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
            "MaxActiveSessions", "MustUpdatePassword",
            "PasswordResetProviderId", "PlayDefaultAudioTrack",
            "RememberAudioSelections", "RememberSubtitleSelections",
            "RowVersion", "SubtitleMode", "SyncPlayAccess", "Username", "NormalizedUsername")
           VALUES (?1, '', 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, '', 1, 1, 1, 0, 0, 0, 'ann', 'ANN')"#,
    )
    .bind(&other)
    .execute(db.writer())
    .await
    .expect("seed the other user");
    let mut episodes = Vec::new();
    for (n, (name, year)) in [
        ("Alpha", 2004),
        ("Bravo", 2003),
        ("Charlie", 2002),
        ("Delta", 2001),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("series-{}", name.to_lowercase());
        let base = 0x8310 + 0x10 * u128::try_from(n).unwrap();
        let mut series = item(Uuid::from_u128(base), BaseItemKind::Series, name);
        series.id = series.id.to_uppercase();
        series.top_parent_id = Some(library.to_string().to_uppercase());
        series.presentation_unique_key = Some(key.clone());
        series.production_year = Some(year);
        let mut episode = item(Uuid::from_u128(base + 1), BaseItemKind::Episode, "Pilot");
        episode.id = episode.id.to_uppercase();
        episode.top_parent_id = Some(library.to_string().to_uppercase());
        episode.series_presentation_unique_key = Some(key);
        episodes.push(episode.id.clone());
        rows.extend([series, episode]);
    }
    persist.save_items(&rows).await.expect("save");
    for (episode, who, played, last_played) in [
        (0, &user.id, true, "2026-01-10 00:00:00.0000000"),
        (1, &user.id, true, "2026-03-10 00:00:00.0000000"),
        (2, &user.id, false, "2026-05-10 00:00:00.0000000"),
        (2, &other, true, "2026-06-10 00:00:00.0000000"),
    ] {
        sql::query(
            r#"INSERT INTO "UserData"
               ("ItemId","UserId","CustomDataKey","IsFavorite","LastPlayedDate",
                "PlayCount","PlaybackPositionTicks","Played")
               VALUES (?1,?2,?1,0,?3,1,?4,?5)"#,
        )
        .bind(&episodes[episode])
        .bind(who)
        .bind(last_played)
        .bind(if played { 0_i64 } else { 5_000_i64 })
        .bind(played)
        .execute(db.writer())
        .await
        .expect("user data");
    }
    user
}

/// `SeriesDatePlayed` orders series by the newest finished episode the user
/// played (`ApplySeriesDatePlayedOrder`, v12.2 QueryBuilding.cs:386-420): the
/// played rows grouped by `SeriesPresentationUniqueKey` and matched on the
/// series' `PresentationUniqueKey`. An unfinished episode does not count, a
/// series never finished sorts as `NULL` (last descending, first ascending),
/// and `SortName` breaks ties ascending in either direction. Without a search
/// the key replaces the whole ordering, so a `ProductionYear` key beside it
/// orders nothing. Without a user, every user's plays count
/// (`OrderMapper.cs:84-87`). With a search, the date is one key among the
/// caller's, after the relevance rank (`OrderMapper.cs:78-83`).
#[tokio::test]
async fn series_date_played_orders_series_by_their_newest_finished_episode() {
    let db = test_db().await;
    let user = series_play_fixture(&db).await;
    let order = |user: Option<ferrofin_db::entities::users::UserEntity>,
                 search_term: Option<&str>,
                 order_by: Vec<(ItemSortBy, SortOrder)>| {
        let db = db.clone();
        let search_term = search_term.map(str::to_owned);
        async move {
            repo(&db)
                .get_item_list(&InternalItemsQuery {
                    user: user.map(Arc::new),
                    search_term,
                    include_item_types: vec![BaseItemKind::Series],
                    order_by,
                    ..Default::default()
                })
                .await
                .expect("query")
                .into_iter()
                .filter_map(|r| r.name)
                .collect::<Vec<_>>()
        }
    };
    let me = Some(user.clone());
    // jellyfin-web's TV Shows "Date played" sort.
    assert_eq!(
        order(
            me.clone(),
            None,
            vec![
                (ItemSortBy::SeriesDatePlayed, SortOrder::Descending),
                (ItemSortBy::SortName, SortOrder::Ascending),
            ]
        )
        .await,
        ["Bravo", "Alpha", "Charlie", "Delta"]
    );
    assert_eq!(
        order(
            me.clone(),
            None,
            vec![(ItemSortBy::SeriesDatePlayed, SortOrder::Ascending)]
        )
        .await,
        ["Charlie", "Delta", "Alpha", "Bravo"]
    );
    assert_eq!(
        order(
            me.clone(),
            None,
            vec![
                (ItemSortBy::ProductionYear, SortOrder::Ascending),
                (ItemSortBy::SeriesDatePlayed, SortOrder::Descending),
            ]
        )
        .await,
        ["Bravo", "Alpha", "Charlie", "Delta"],
        "the other keys are dropped, as upstream"
    );
    // No user: the other user's June finish puts Charlie first.
    assert_eq!(
        order(
            None,
            None,
            vec![(ItemSortBy::SeriesDatePlayed, SortOrder::Descending)]
        )
        .await,
        ["Charlie", "Bravo", "Alpha", "Delta"]
    );
    // A search keeps the caller's keys: Alpha, Charlie and Delta all contain
    // the term alike, so the date leads and `SortName` follows it.
    assert_eq!(
        order(
            me,
            Some("l"),
            vec![
                (ItemSortBy::SeriesDatePlayed, SortOrder::Descending),
                (ItemSortBy::SortName, SortOrder::Descending),
            ]
        )
        .await,
        ["Alpha", "Delta", "Charlie"]
    );
}

/// The series dates come from one pass over the user's played rows, grouped
/// once and looked up per series through an index SQLite builds on the
/// grouped result, as upstream's pre-aggregated join is: never a walk of the
/// user's `UserData` per series row.
#[tokio::test]
async fn series_date_played_plan_groups_the_users_plays_once() {
    use ferrofin_core::translate_query::{QueryShape, build_query};

    let db = sqlite_db().await;
    let user = series_play_fixture(&db).await;
    let filter = InternalItemsQuery {
        user: Some(Arc::new(user)),
        include_item_types: vec![BaseItemKind::Series],
        order_by: vec![
            (ItemSortBy::SeriesDatePlayed, SortOrder::Descending),
            (ItemSortBy::SortName, SortOrder::Ascending),
        ],
        limit: Some(100),
        ..Default::default()
    };
    let (sql, args) = build_query(&filter, QueryShape::FullRows)
        .build()
        .into_parts();
    let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
    let plan = QueryBuilder::with_arguments(sql, args)
        .build()
        .fetch_all(db.pool())
        .await
        .expect("explain")
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(plan.contains("MATERIALIZE series_plays"), "{plan}");
    assert!(
        plan.contains("SEARCH series_plays USING AUTOMATIC"),
        "looked up per series by key: {plan}"
    );
}

/// `ImageProcessor.ProcessImage`'s `autoOrient` comes back with the image
/// rows: a photo is oriented unless its stored orientation is `TopLeft`, and
/// nothing else is. So does whether the owner is a Live TV channel or
/// programme. The rows are those `get_image_infos` reads.
#[tokio::test]
async fn image_infos_carry_what_their_owner_decides_about_serving_them() {
    use ferrofin_model::entities::ImageType;
    use ferrofin_traits::options::{ItemImageInfo, ItemImagesToServe};

    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let rotated = Uuid::new_v4();
    let upright = Uuid::new_v4();
    let unknown = Uuid::new_v4();
    let movie = Uuid::new_v4();
    let channel = Uuid::new_v4();
    let program = Uuid::new_v4();
    // Stored the way the image rows' foreign key reads it.
    let with_data = |id: Uuid, kind, data: Option<&str>| BaseItemEntity {
        id: id.to_string().to_uppercase(),
        data: data.map(str::to_owned),
        ..item(id, kind, "Item")
    };
    persist
        .save_items(&[
            with_data(
                rotated,
                BaseItemKind::Photo,
                Some(r#"{"Orientation":"RightTop"}"#),
            ),
            with_data(
                upright,
                BaseItemKind::Photo,
                Some(r#"{"Orientation":"TopLeft"}"#),
            ),
            with_data(unknown, BaseItemKind::Photo, None),
            with_data(
                movie,
                BaseItemKind::Movie,
                Some(r#"{"Orientation":"RightTop"}"#),
            ),
            with_data(channel, BaseItemKind::LiveTvChannel, None),
            with_data(program, BaseItemKind::LiveTvProgram, None),
        ])
        .await
        .expect("save");
    for id in [rotated, upright, unknown, movie, channel, program] {
        let image = |image_type| ItemImageInfo {
            path: format!("/media/{id}.jpg"),
            image_type,
            date_modified: chrono::Utc::now(),
            ..ItemImageInfo::default()
        };
        persist
            .save_item_images(id, &[image(ImageType::Primary), image(ImageType::Thumb)])
            .await
            .expect("images");
    }

    let repo = repo(&db);
    for (id, expected) in [
        (rotated, true),
        (upright, false),
        (unknown, true),
        (movie, false),
        (channel, false),
        (program, false),
    ] {
        let served = repo.get_image_infos_to_serve(id).await.expect("read");
        assert_eq!(served.auto_orient, expected, "{id}");
        assert_eq!(served.live_tv, id == channel || id == program, "{id}");
        assert_eq!(served.images, repo.get_image_infos(id).await.expect("read"));
    }
    let served = repo
        .get_image_infos_to_serve(Uuid::new_v4())
        .await
        .expect("read");
    assert_eq!(served, ItemImagesToServe::default());

    if is_sqlite(&db) {
        // The owner is read by primary key beside the image rows' own index, and
        // that index already yields the order: no scan, no sort.
        let shown = plan(
            &db,
            r#"SELECT ii.*, bi."Type" = 'x' AS "IsPhoto",
                CASE WHEN bi."Type" = 'x' THEN bi."Data" END AS "PhotoData",
                bi."Type" IN ('a', 'b') AS "IsLiveTv"
            FROM "BaseItemImageInfos" ii
            JOIN "BaseItems" bi ON bi."Id" = ii."ItemId"
            WHERE ii."ItemId" = 'y'
            ORDER BY ii."ImageType", ii.rowid"#,
        )
        .await;
        assert!(
            shown.contains("SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)")
                && shown.contains("SEARCH ii USING INDEX")
                && !shown.contains("SCAN")
                && !shown.contains("TEMP B-TREE"),
            "{shown}"
        );
    }
}

/// What `GET /Items`' `albums` and `artists` name filters resolve to and
/// filter by. An album name is the first `MusicAlbum` of that `CleanName` by
/// `SortName` (`GetItemIds(new InternalItemsQuery { IncludeItemTypes =
/// [MusicAlbum], Name = name, Limit = 1 })`); `AlbumIds` keeps the album's
/// tracks; and the nil id an unknown name takes matches nothing for
/// `AlbumIds` and `ArtistIds`.
#[tokio::test]
async fn album_and_artist_filters_and_the_unresolved_name_id() {
    use ferrofin_db::enums::ItemValueType;
    use ferrofin_db::store::guid_to_db;
    let db = test_db().await;
    let persist = FerrofinItemPersistenceService::new(db.clone());
    let repository = repo(&db);
    // The album that sorts first has the larger id, so neither id nor
    // insertion order can pass for the SortName order.
    let (first, second, other) = (
        Uuid::from_u128(0xD02),
        Uuid::from_u128(0xD01),
        Uuid::from_u128(0xD03),
    );
    let (in_first, in_second, in_other) = (
        Uuid::from_u128(0xD11),
        Uuid::from_u128(0xD12),
        Uuid::from_u128(0xD13),
    );
    let album = |id, name: &str, sort: &str| BaseItemEntity {
        id: guid_to_db(id),
        sort_name: Some(sort.to_owned()),
        is_folder: true,
        ..item(id, BaseItemKind::MusicAlbum, name)
    };
    let track = |id, parent: Uuid| BaseItemEntity {
        id: guid_to_db(id),
        parent_id: Some(guid_to_db(parent)),
        ..item(id, BaseItemKind::Audio, "Track")
    };
    persist
        .save_items(&[
            album(second, "Greatest Hits", "Greatest Hits 2"),
            album(first, "Greatest Hits", "Greatest Hits 1"),
            album(other, "Other", "Other"),
        ])
        .await
        .unwrap();
    persist
        .save_items(&[
            track(in_first, first),
            track(in_second, second),
            track(in_other, other),
        ])
        .await
        .unwrap();
    persist
        .save_item_values(
            in_first,
            &[(i32::from(ItemValueType::Artist), "Test Artist".to_owned())],
        )
        .await
        .unwrap();

    let by_name = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::MusicAlbum],
        name: Some("Greatest Hits".to_owned()),
        limit: Some(1),
        ..Default::default()
    };
    assert_eq!(repository.get_item_ids(&by_name).await.unwrap(), [first]);

    let tracks = |album_ids: Vec<Uuid>, artist_ids: Vec<Uuid>| InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Audio],
        album_ids,
        artist_ids,
        ..Default::default()
    };
    assert_eq!(
        repository
            .get_item_ids(&tracks(vec![first], Vec::new()))
            .await
            .unwrap(),
        [in_first]
    );
    let item_ids = repository
        .get_item_ids(&tracks(vec![Uuid::nil()], Vec::new()))
        .await
        .unwrap();
    assert!(item_ids.is_empty(), "{item_ids:?}");
    let item_ids = repository
        .get_item_ids(&tracks(Vec::new(), vec![Uuid::nil()]))
        .await
        .unwrap();
    assert!(item_ids.is_empty(), "{item_ids:?}");
    let artist = repository
        .get_item_ids(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::MusicArtist],
            name: Some("Test Artist".to_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(artist.len(), 1, "saving the value materialized the artist");
    assert_eq!(
        repository
            .get_item_ids(&tracks(Vec::new(), artist))
            .await
            .unwrap(),
        [in_first]
    );
}
