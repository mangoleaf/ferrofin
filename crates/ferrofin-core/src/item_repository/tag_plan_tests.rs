//! How PostgreSQL checks an item against those that a user's blocked and allowed tags reach:
//! each list is made once and looked up by hash, however long it is (gl-2349).
//!
//! Needs the server that `FERROFIN_TEST_DATABASE_URL` names, and returns early without it.

use ferrofin_db::test_support::postgres::{TestServer, generic_plan, plan};

use super::*;
use crate::translate_query::build_query;

/// 10,000 films in a folder. Each film has both tags, and so has the folder. PostgreSQL knows that
/// these lists are long, and the `DO` block leaves it too little memory to look them up by hash.
/// (With its defaults, that takes about 131,000 ids.) Without the arrays it would go through each
/// list for each film.
const FILL: &str = r#"SET session_replication_role = replica;
    INSERT INTO "BaseItems" ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
    SELECT 'film' || n, 'MediaBrowser.Controller.Entities.Movies.Movie', false, false, false, true, false, false, false FROM generate_series(1, 10000) AS n;
    INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") SELECT 'film' || n, 'folder' FROM generate_series(1, 10000) AS n;
    INSERT INTO "ItemValues" ("ItemValueId", "Type", "Value", "CleanValue") VALUES ('blocked', 4, 'gore', 'gore'), ('allowed', 4, 'kids', 'kids');
    INSERT INTO "ItemValuesMap" ("ItemId", "ItemValueId")
    SELECT id, tag FROM (SELECT 'film' || n FROM generate_series(1, 10000) AS n UNION ALL SELECT 'folder') AS items (id), (VALUES ('blocked'), ('allowed')) AS tags (tag);
    ANALYZE;
    DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET work_mem = ''64kB''', current_database());
      EXECUTE format('ALTER DATABASE %I SET hash_mem_multiplier = 1', current_database()); END $$"#;

#[tokio::test]
async fn the_items_a_tag_reaches_are_looked_up_by_hash() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let held = server.migrated().await;
    held.execute(FILL).await;
    let db = held.open().await;

    let filter = InternalItemsQuery {
        exclude_inherited_tags: vec!["gore".into()],
        include_inherited_tags: vec!["kids".into()],
        ..InternalItemsQuery::default()
    };
    let statement = || build_query(&filter, QueryShape::FullRows).build();
    let of_these = plan(db.pool(), statement()).await.join("\n");
    let of_any = generic_plan(db.pool(), statement()).await.join("\n");
    for (lines, binds) in [(of_these, "these binds"), (of_any, "any binds")] {
        // On the item, its series, its library and a folder above it, for each tag.
        assert_eq!(
            lines.matches("(hashed SubPlan").count(),
            8,
            "{binds}\n{lines}"
        );
    }
}
