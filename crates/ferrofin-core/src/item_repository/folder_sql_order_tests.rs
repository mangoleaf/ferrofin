//! A folder listing sorted by a key the in-memory sort does not cover
//! (`IsFolder,SortName`, jellyfin-web's default for a folder view) takes its
//! order from SQL. The children are already loaded, so SQL returns only their
//! ids: the rows handed in come back in SQL's order, less the ids SQL does not
//! return, and no row is decoded a second time (gl-1260).

use super::*;
use crate::latest_tv_repository::explain;
use crate::test_support::{
    fetch_item, save_item, seed_folder_item, seed_named_item, seed_user_with_defaults, test_db,
};
use crate::translate_query::build_query;
use ferrofin_db::test_support::is_sqlite;
use ferrofin_model::dto::SortOrder;
use ferrofin_model::live_tv::ItemSortBy;

#[tokio::test]
async fn sql_ordered_folder_children_keep_the_rows_handed_in() {
    let db = test_db().await;
    let repo = FerrofinItemRepository::new(
        db.clone(),
        Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
    );
    let mut rows = Vec::new();
    for (kind, name) in [
        (BaseItemKind::Movie, "Charlie"),
        (BaseItemKind::Folder, "Bravo"),
        (BaseItemKind::Movie, "Alpha"),
    ] {
        let id = Uuid::new_v4();
        if kind == BaseItemKind::Folder {
            seed_folder_item(&db, id, kind, name, None).await;
        } else {
            seed_named_item(&db, id, kind, name).await;
        }
        let mut row = fetch_item(&db, id).await;
        row.sort_name = Some(name.to_lowercase());
        save_item(&db, &row).await;
        rows.push(fetch_item(&db, id).await);
    }
    // What the caller loaded, not what is stored: the sort must hand it back.
    for row in &mut rows {
        row.overview = Some(format!(
            "loaded {}",
            row.name.as_deref().unwrap_or_default()
        ));
    }
    // An id SQL does not return is left out, as the re-read left it out.
    rows.push(BaseItemEntity {
        id: Uuid::new_v4().to_string(),
        name: Some("Unstored".to_owned()),
        ..Default::default()
    });
    let query = InternalItemsQuery {
        order_by: vec![
            (ItemSortBy::IsFolder, SortOrder::Ascending),
            (ItemSortBy::SortName, SortOrder::Ascending),
        ],
        ..Default::default()
    };
    let sorted = repo.sort_folder_children(rows, &query).await.unwrap();
    let names: Vec<_> = sorted
        .iter()
        .filter_map(|row| row.name.as_deref())
        .collect();
    assert_eq!(names, ["Alpha", "Charlie", "Bravo"]);
    for row in &sorted {
        assert_eq!(
            row.overview.as_deref(),
            Some(format!("loaded {}", row.name.as_deref().unwrap_or_default()).as_str())
        );
    }
}

/// Reading only the ids must not change the plan, so SQL keeps the order, ties
/// included, that the full-row read it replaced gave.
#[tokio::test]
async fn reading_only_the_ids_keeps_the_full_row_plan() {
    let db = test_db().await;
    let user = Arc::new(seed_user_with_defaults(&db, Uuid::new_v4()).await);
    let rows: Vec<_> = Vec::from_fn(200, |_| BaseItemEntity {
        id: Uuid::new_v4().to_string(),
        ..Default::default()
    });
    for order_by in [
        vec![
            (ItemSortBy::IsFolder, SortOrder::Ascending),
            (ItemSortBy::SortName, SortOrder::Ascending),
        ],
        vec![
            (ItemSortBy::DateCreated, SortOrder::Descending),
            (ItemSortBy::SortName, SortOrder::Ascending),
        ],
    ] {
        let filter = InternalItemsQuery {
            user: Some(Arc::clone(&user)),
            order_by,
            ..Default::default()
        };
        let query = folder_sql_order_query(&rows, &filter);
        let ids = explain(&db, build_query(&query, QueryShape::IdsOnly)).await;
        let full = explain(&db, build_query(&query, QueryShape::FullRows)).await;
        assert_eq!(ids, full);
        assert!(ids.contains("USE TEMP B-TREE FOR ORDER BY"), "{ids}");
    }
}

/// A folder on either side of the most ids one statement binds (gl-2142): the
/// binds before the ids (the user's rating limit) and after them (the
/// user-data sorts) count too, and both forms of the list read the children by
/// key.
#[tokio::test]
async fn a_folder_at_the_bind_limit_is_sorted_by_every_user_data_key() {
    let db = test_db().await;
    let repo = FerrofinItemRepository::new(
        db.clone(),
        Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
    );
    let mut user = seed_user_with_defaults(&db, Uuid::new_v4()).await;
    user.max_parental_rating_score = Some(10);
    let filter = InternalItemsQuery {
        user: Some(Arc::new(user)),
        order_by: [
            ItemSortBy::IsFolder,
            ItemSortBy::IsPlayed,
            ItemSortBy::IsUnplayed,
            ItemSortBy::DatePlayed,
            ItemSortBy::PlayCount,
            ItemSortBy::IsFavoriteOrLiked,
            ItemSortBy::SortName,
        ]
        .map(|by| (by, SortOrder::Ascending))
        .to_vec(),
        ..Default::default()
    };
    let mut stored = Vec::new();
    for name in ["Charlie", "Alpha", "Bravo"] {
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Photo, name).await;
        let mut row = fetch_item(&db, id).await;
        row.sort_name = Some(name.to_lowercase());
        save_item(&db, &row).await;
        stored.push(row);
    }
    // The stored children, last of `count`: SQL leaves the others out.
    let children = |count: usize| {
        let mut rows = Vec::from_fn(count - stored.len(), |n| BaseItemEntity {
            id: Uuid::from_u128(n as u128 + 1).to_string(),
            ..Default::default()
        });
        rows.extend(stored.iter().cloned());
        rows
    };
    let statement = |rows: &[BaseItemEntity]| {
        build_query(&folder_sql_order_query(rows, &filter), QueryShape::IdsOnly)
    };
    let binds = |sql: &str| sql.matches('?').count();
    let small = statement(&stored);
    let (before, _) = small.sql().split_once(r#"bi."Id" IN ("#).unwrap();
    // The placeholder id and the two halves of the rating limit.
    assert_eq!(binds(before), 7);

    let fits = crate::translate_query::MAX_LIST_BINDS - binds(before);
    for (count, json) in [
        (fits, false),
        (fits + 1, true),
        (crate::translate_query::MAX_BINDS - binds(before), true),
        (crate::translate_query::MAX_BINDS + 1, true),
    ] {
        let rows = children(count);
        let built = statement(&rows);
        let sql = built.sql();
        assert_eq!(sql.contains("json_each"), json, "{count}");
        assert!(binds(sql) <= crate::translate_query::MAX_BINDS, "{count}");
        if is_sqlite(&db) {
            let plan = explain(&db, statement(&rows)).await;
            assert!(
                plan.contains("SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
                "{count}: {plan}"
            );
        }
        let sorted = repo.sort_folder_children(rows, &filter).await.unwrap();
        let names: Vec<_> = sorted
            .iter()
            .filter_map(|row| row.name.as_deref())
            .collect();
        assert_eq!(names, ["Alpha", "Bravo", "Charlie"], "{count}");
    }
}
