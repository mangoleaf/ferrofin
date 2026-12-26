//! What PostgreSQL reads of `AncestorIds` for the statements that start from a few items, beside
//! 20,000 episodes with four folders each: those rows alone, with the plan for the statement's
//! binds and with the one for any (gl-2347).
//!
//! Needs the server that `FERROFIN_TEST_DATABASE_URL` names, and returns early without it.

use ferrofin_db::test_support::postgres::{TestServer, generic_plan, plan};

use super::*;
use crate::test_support::seed_user_with_defaults;
use crate::translate_query::build_query;

const USER: Uuid = Uuid::from_u128(0x2347_0009);

/// Every episode is below the root, the library, its show and its season, and the user has
/// watched 2,000 of them and started ten. With fewer watched, PostgreSQL looks the folders up
/// of its own accord.
const FILL: &str = r#"SET session_replication_role = replica;
    INSERT INTO "BaseItems" ("Id", "Type", "TopParentId", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
    SELECT 'episode' || n, 'MediaBrowser.Controller.Entities.TV.Episode', '00000000-0000-0000-0000-000023471001', false, false, false, false, false, false, false FROM generate_series(1, 20000) AS n
    UNION ALL SELECT '00000000-0000-0000-0000-00002347' || to_hex(4096 + n), 'MediaBrowser.Controller.Entities.' || CASE WHEN n < 2 THEN 'Folder' WHEN n < 102 THEN 'TV.Series' ELSE 'TV.Season' END,
      '00000000-0000-0000-0000-000023471001', true, false, false, false, false, false, false FROM generate_series(0, 201) AS n;
    INSERT INTO "AncestorIds" ("ItemId", "ParentItemId")
    SELECT 'episode' || n, '00000000-0000-0000-0000-00002347' || to_hex(4096 + folder)
    FROM generate_series(1, 20000) AS n, LATERAL (VALUES (0), (1), (2 + n % 100), (102 + n % 100)) AS folders (folder);
    INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount", "PlaybackPositionTicks", "Played")
    SELECT 'episode' || n, '00000000-0000-0000-0000-000023470009', 'key', false, 1, CASE WHEN n > 2000 THEN 1 ELSE 0 END, n <= 2000 FROM generate_series(1, 2010) AS n;
    ANALYZE"#;

#[tokio::test]
async fn the_folders_of_a_few_items_are_looked_up() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let held = server.migrated().await;
    let db = held.open().await;
    let user = Arc::new(seed_user_with_defaults(&db, USER).await);
    held.execute(FILL).await;

    let started = InternalItemsQuery {
        user: Some(user),
        is_resumable: Some(true),
        recursive: true,
        limit: Some(12),
        ..InternalItemsQuery::default()
    };
    let to_continue = || build_query(&started, QueryShape::FullRows);
    let statements: [(&str, &dyn Fn() -> QueryBuilder<'static>); 1] =
        [("what the user can resume", &to_continue)];
    for (what, statement) in statements {
        let of_these = plan(db.pool(), statement().build()).await;
        let of_any = generic_plan(db.pool(), statement().build()).await;
        for (lines, binds) in [(of_these, "these binds"), (of_any, "any binds")] {
            // A lookup has its condition on the next line. A read of the whole table or of a
            // whole index has none.
            let whole = lines.iter().enumerate().find(|(n, line)| {
                let next = lines.get(n + 1).is_some_and(|next| next.contains("Cond:"));
                line.contains(r#" on "AncestorIds""#) && !next
            });
            assert_eq!(whole, None, "{what}, {binds}\n{}", lines.join("\n"));
        }
    }
}
