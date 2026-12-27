//! The checks on a user's blocked and allowed tags. Each compares an item with the ids that
//! the tags reach. The first test pins the plan on PostgreSQL (gl-2349) and returns early
//! without `FERROFIN_TEST_DATABASE_URL`; the second runs on both databases.

use ferrofin_db::test_support::postgres::{TestServer, generic_plan, plan};
use ferrofin_db::test_support::test_db;
use ferrofin_traits::persistence::ItemPersistenceService as _;

use super::*;
use crate::translate_query::build_query;

/// 10,000 films in a folder. Each film has the tags `gore` and `kids`, and so has the folder; one
/// film in a thousand has `rare`. PostgreSQL knows that the first two lists are long, and the `DO`
/// block leaves it too little memory to look them up by hash. (With its defaults, that takes about
/// 131,000 ids.) Without the arrays it would go through each list for each film.
const FILL: &str = r#"SET session_replication_role = replica;
    INSERT INTO "BaseItems" ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
    SELECT 'film' || n, 'MediaBrowser.Controller.Entities.Movies.Movie', false, false, false, true, false, false, false FROM generate_series(1, 10000) AS n;
    INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") SELECT 'film' || n, 'folder' FROM generate_series(1, 10000) AS n;
    INSERT INTO "ItemValues" ("ItemValueId", "Type", "Value", "CleanValue") VALUES ('gore', 4, 'gore', 'gore'), ('kids', 4, 'kids', 'kids'), ('rare', 4, 'rare', 'rare');
    INSERT INTO "ItemValuesMap" ("ItemId", "ItemValueId")
    SELECT id, tag FROM (SELECT 'film' || n FROM generate_series(1, 10000) AS n UNION ALL SELECT 'folder') AS items (id), (VALUES ('gore'), ('kids')) AS tags (tag);
    INSERT INTO "ItemValuesMap" ("ItemId", "ItemValueId") SELECT 'film' || n * 1000, 'rare' FROM generate_series(1, 10) AS n;
    ANALYZE;
    DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET work_mem = ''64kB''', current_database());
      EXECUTE format('ALTER DATABASE %I SET hash_mem_multiplier = 1', current_database()); END $$"#;

/// Each list is made once and looked up by hash, however long it is. The items below tagged folders
/// come from one read of the index. And each check on a blocked tag has the form that PostgreSQL
/// expects nearly all items to pass.
#[rstest::rstest]
#[case::common("gore", "kids")]
#[case::rare("rare", "kids")]
#[tokio::test]
async fn the_items_a_tag_reaches_are_looked_up_by_hash(
    #[case] blocked: &str,
    #[case] allowed: &str,
) {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let held = server.migrated().await;
    held.execute(FILL).await;
    let db = held.open().await;

    let filter = InternalItemsQuery {
        exclude_inherited_tags: vec![blocked.into()],
        include_inherited_tags: vec![allowed.into()],
        ..InternalItemsQuery::default()
    };
    let statement = || build_query(&filter, QueryShape::FullRows).build();
    let of_these = plan(db.pool(), statement()).await.join("\n");
    let of_any = generic_plan(db.pool(), statement()).await.join("\n");
    for (lines, binds) in [(of_these, "these binds"), (of_any, "any binds")] {
        // Each tag has four checks: on the item, its series, its library and the folders above.
        // `NULLIF` is only in the blocked tag's, and each tag has one list for the folders.
        for (part, times) in [
            ("(hashed SubPlan", 8),
            ("NULLIF(", 4),
            (r#"Index Cond: ("ParentItemId" = ANY"#, 2),
        ] {
            let found = lines.matches(part).count();
            assert_eq!(found, times, "{part} for {binds}\n{lines}");
        }
    }
}

const MAP: &str = r#""ItemValuesMap" tag_map"#;
const MAP_WITH_NULL: &str = r#"(SELECT "ItemId", "ItemValueId" FROM "ItemValuesMap"
    UNION ALL SELECT NULL, "ItemValueId" FROM "ItemValues") tag_map"#;
const PARENTS: &str = r#""AncestorIds" tag_parent"#;
const PARENTS_WITH_NULL: &str = r#"(SELECT "ItemId", "ParentItemId" FROM "AncestorIds"
    UNION ALL SELECT NULL, "ItemId" FROM "ItemValuesMap") tag_parent"#;

/// If a list ever has a NULL, a blocked tag hides the item and an allowed one doesn't show it. The
/// columns are `NOT NULL`, so the test writes the NULL into the statement that the server sends,
/// into one of the four lists at a time: `nth` counts them in the order they are written, item,
/// series, library.
#[rstest::rstest]
#[case::item(MAP, MAP_WITH_NULL, 0)]
#[case::series(MAP, MAP_WITH_NULL, 1)]
#[case::library(MAP, MAP_WITH_NULL, 2)]
#[case::folder(PARENTS, PARENTS_WITH_NULL, 0)]
#[tokio::test]
async fn a_null_among_the_tagged_ids_never_shows_an_item(
    #[case] table: &str,
    #[case] with_null: &str,
    #[case] nth: usize,
) {
    let db = test_db().await;
    let film = |n| BaseItemEntity {
        id: guid_to_db(Uuid::from_u128(n)),
        type_: "MediaBrowser.Controller.Entities.Movies.Movie".into(),
        series_id: Some(guid_to_db(Uuid::from_u128(10 + n))),
        top_parent_id: Some(guid_to_db(Uuid::from_u128(20 + n))),
        ..BaseItemEntity::default()
    };
    let items = crate::FerrofinItemPersistenceService::new(db.clone());
    items.save_items(&[film(5), film(6)]).await.expect("films");
    let gore = [(i32::from(ItemValueType::Tags), "gore".to_owned())];
    let tagged = Uuid::from_u128(6);
    items.save_item_values(tagged, &gore).await.expect("tag");

    let blocked = InternalItemsQuery {
        exclude_inherited_tags: vec!["gore".into()],
        ..InternalItemsQuery::default()
    };
    let allowed = InternalItemsQuery {
        include_inherited_tags: vec!["gore".into()],
        ..InternalItemsQuery::default()
    };
    // Without the NULL, the first shows the untagged film and the second the tagged one.
    for (filter, kind, shown_with_null) in [(blocked, "blocked", 0), (allowed, "allowed", 1)] {
        let statement = || build_query(&filter, QueryShape::FullRows).build();
        let shown = statement().fetch_all(db.pool()).await.expect("items").len();
        assert_eq!(shown, 1, "{kind}");

        let (text, binds) = statement().into_parts();
        let mut text = text.as_str().to_owned();
        let at = text.match_indices(table).nth(nth).expect("the list").0;
        text.replace_range(at..at + table.len(), with_null);
        let statement = QueryBuilder::with_arguments(text, binds).build();
        let shown = statement.fetch_all(db.pool()).await.expect("items").len();
        assert_eq!(shown, shown_with_null, "{kind}, with a NULL");
    }
}
