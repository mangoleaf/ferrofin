//! What PostgreSQL reads of `AncestorIds` for the statements that start from a few items or
//! folders, beside 20,000 episodes with four folders each: those rows alone, with the plan for
//! the statement's binds and with the one for any (gl-2347). And what it reads of `BaseItems` to
//! tell whether a resume query can match anything there.
//!
//! Needs the server that `FERROFIN_TEST_DATABASE_URL` names, and returns early without it.

use ferrofin_db::test_support::postgres::{TestServer, generic_plan, plan};

use super::*;
use crate::test_support::seed_user_with_defaults;
use crate::translate_query::{
    LINKED_DESCENDANT_IDS, build_query, build_query_on, linked_descendant_binds,
};

const USER: Uuid = Uuid::from_u128(0x2347_0009);
const COLLECTION: Uuid = Uuid::from_u128(0x2347_0008);

/// The folder `n`: the root, the library, then 100 shows and 100 seasons.
fn folder(n: u128) -> Uuid {
    Uuid::from_u128(0x2347_1000 + n)
}

/// Every episode is below the root, the library, its show and its season. A collection holds
/// three of the shows, and the user has watched 2,000 episodes and started ten. With fewer
/// episodes in a show or fewer watched, PostgreSQL looks the folders up of its own accord.
const FILL: &str = r#"SET session_replication_role = replica;
    INSERT INTO "BaseItems" ("Id", "Type", "TopParentId", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
    SELECT 'episode' || n, 'MediaBrowser.Controller.Entities.TV.Episode', '00000000-0000-0000-0000-000023471001', false, false, false, false, false, false, false FROM generate_series(1, 20000) AS n
    UNION ALL SELECT '00000000-0000-0000-0000-00002347' || to_hex(4096 + n), 'MediaBrowser.Controller.Entities.' || CASE WHEN n < 2 THEN 'Folder' WHEN n < 102 THEN 'TV.Series' ELSE 'TV.Season' END,
      '00000000-0000-0000-0000-000023471001', true, false, false, false, false, false, false FROM generate_series(0, 201) AS n
    UNION ALL SELECT '00000000-0000-0000-0000-000023470008', 'MediaBrowser.Controller.Entities.Movies.BoxSet', NULL, true, false, false, false, false, false, false;
    INSERT INTO "AncestorIds" ("ItemId", "ParentItemId")
    SELECT 'episode' || n, '00000000-0000-0000-0000-00002347' || to_hex(4096 + folder)
    FROM generate_series(1, 20000) AS n, LATERAL (VALUES (0), (1), (2 + n % 100), (102 + n % 100)) AS folders (folder);
    INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
    SELECT '00000000-0000-0000-0000-000023470008', n, '00000000-0000-0000-0000-00002347' || to_hex(4098 + n), 0 FROM generate_series(0, 2) AS n;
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

    let roots = DescendantQueryRoots {
        parent_id: COLLECTION,
        closure_roots: vec![folder(2), folder(3), folder(4)],
        link_roots: vec![COLLECTION],
    };
    let in_the_collection = || {
        let mut qb = QueryBuilder::new("");
        for (sql, bind) in LINKED_DESCENDANT_IDS
            .iter()
            .zip(linked_descendant_binds(&roots))
        {
            qb.push(*sql).push_bind(bind);
        }
        qb
    };
    let show = InternalItemsQuery {
        ancestor_ids: vec![folder(2)],
        drive_from_parent_subtree: true,
        ..InternalItemsQuery::default()
    };
    let in_the_show = || build_query_on(db.backend(), &show, QueryShape::FullRows);
    let started = InternalItemsQuery {
        user: Some(user),
        is_resumable: Some(true),
        recursive: true,
        limit: Some(12),
        ..InternalItemsQuery::default()
    };
    let to_continue = || build_query(&started, QueryShape::FullRows);
    let statements: [(&str, &dyn Fn() -> QueryBuilder<'static>); 3] = [
        ("a collection's items", &in_the_collection),
        ("a show's items", &in_the_show),
        ("what the user can resume", &to_continue),
    ];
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

/// Whether the library holds what a resume query names, or any show, is an index lookup for
/// each kind and media type. Where it holds none, reading the table for one reads all of it,
/// and so does, before PostgreSQL 18, an index that begins with another column.
#[tokio::test]
async fn an_item_a_resume_query_names_is_looked_up() {
    use ferrofin_model::data::{BaseItemKind, MediaType};
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let held = server.migrated().await;
    let db = held.open().await;
    let user = Arc::new(seed_user_with_defaults(&db, USER).await);
    held.execute(FILL).await;
    // As a library has them: three media types, so PostgreSQL expects a third of the items to
    // have any one, and presentation keys, which make a third of the index that begins with the
    // media type larger than all of a shorter one.
    held.execute(
        r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = md5("Id"), "MediaType" = CASE
           WHEN "IsFolder" THEN 'Unknown' WHEN "Id" < 'episode15' THEN 'Audio' ELSE 'Video' END"#,
    )
    .await;
    held.execute("VACUUM ANALYZE").await;
    let version = held.server_version_num().await;

    let resume = |include_item_types, media_types| InternalItemsQuery {
        user: Some(user.clone()),
        is_resumable: Some(true),
        recursive: true,
        include_item_types,
        media_types,
        limit: Some(12),
        ..InternalItemsQuery::default()
    };
    for filter in [
        resume(vec![BaseItemKind::Trailer], vec![]),
        resume(vec![BaseItemKind::Movie, BaseItemKind::Video], vec![]),
        resume(vec![], vec![MediaType::Book]),
        resume(vec![], vec![]),
        InternalItemsQuery {
            top_parent_ids: vec![folder(500)],
            ..resume(vec![], vec![])
        },
    ] {
        let case = format!("{:?} {:?}", filter.include_item_types, filter.media_types);
        let statement = || build_query(&filter, QueryShape::FullRows);
        let of_these = plan(db.pool(), statement().build()).await;
        let of_any = generic_plan(db.pool(), statement().build()).await;
        for (lines, binds) in [(of_these, "these binds"), (of_any, "any binds")] {
            let text = lines.join("\n");
            let read: Vec<&String> = lines
                .iter()
                .filter(|line| line.contains(r#" on "BaseItems" m"#))
                .collect();
            assert!(!read.is_empty(), "{case}, {binds}\n{text}");
            assert!(
                read.iter().all(|line| !line.contains("Seq Scan")),
                "{case}, {binds}\n{text}"
            );
            let by_another = filter.top_parent_ids.is_empty()
                && version < 180_000
                && text.contains("IX_BaseItems_TopParentId_");
            assert!(!by_another, "{case}, {binds}\n{text}");
            // The played items are read after that lookup, so not at all when it finds nothing.
            if filter.include_item_types.is_empty() && filter.media_types.is_empty() {
                let at = |table: &str| lines.iter().position(|line| line.contains(table));
                let played = at(r#" on "BaseItems" v2"#);
                assert!(
                    played.is_some() && at(r#" on "BaseItems" m"#) < played,
                    "{case}, {binds}\n{text}"
                );
            }
        }
    }
}
