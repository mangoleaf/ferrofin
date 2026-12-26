//! What PostgreSQL reads for the statements whose text tells it how: lists of names beside
//! 20,000 artists, a folder's children, and what a user can resume. Without that text each
//! of these plans is another one, with the statement's binds or with any.
//!
//! Needs the server that `FERROFIN_TEST_DATABASE_URL` names, and returns early without it.

use ferrofin_db::test_support::postgres::{TestDatabase, TestServer, generic_plan, plan};
use ferrofin_model::data::MediaType;

use super::*;
use crate::test_support::seed_user_with_defaults;
use crate::translate_query::build_query;

const MUSIC: Uuid = Uuid::from_u128(0x2332_0001);
const VINYL: Uuid = Uuid::from_u128(0x2332_0002);
const FILMS: Uuid = Uuid::from_u128(0x2332_0003);
const USER: Uuid = Uuid::from_u128(0x2332_0004);

/// 20,000 tracks in one library and 20 in another, each with an artist of its own, one of
/// 40 genres and one of 300 studios. And 5,000 films, all watched, half of them not to the
/// end.
const FILL: &str = r#"
   WITH items (id, type, name, top, media) AS (
     SELECT '00000000-0000-0000-0000-00002332000' || n, 'Folder', 'library' || n, NULL, NULL FROM generate_series(1, 3) AS n
     UNION ALL SELECT upper(md5(kind || n)::uuid::text), type, kind || n, '00000000-0000-0000-0000-00002332000' || top, media
     FROM (VALUES ('track', 'Audio.Audio', 1, 'Audio', 20000), ('vinyl', 'Audio.Audio', 2, 'Audio', 20), ('film', 'Movies.Movie', 3, 'Video', 5000),
       ('artist', 'Audio.MusicArtist', NULL, NULL, 20020), ('genre', 'Audio.MusicGenre', NULL, NULL, 40), ('studio', 'Studio', NULL, NULL, 300)
     ) AS kinds (kind, type, top, media, many), generate_series(1, many) AS n)
   INSERT INTO "BaseItems" ("Id", "Type", "CleanName", "SortName", "PresentationUniqueKey", "TopParentId", "ParentId", "MediaType",
     "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
   SELECT id, 'MediaBrowser.Controller.Entities.' || type, name, name, name, top, top, media, false, false, false, false, false, false, false FROM items;
   INSERT INTO "ItemValues" ("ItemValueId", "Type", "Value", "CleanValue")
   SELECT upper(md5('value' || kind || n)::uuid::text), type, kind || n, kind || n
   FROM (VALUES ('artist', 0, 20020), ('genre', 2, 40), ('studio', 3, 300)) AS kinds (kind, type, many), generate_series(1, many) AS n;
   INSERT INTO "ItemValuesMap" ("ItemId", "ItemValueId")
   SELECT upper(md5(item || n)::uuid::text), upper(md5('value' || kind || place)::uuid::text)
   FROM (VALUES ('track', 0, 20000), ('vinyl', 20000, 20)) AS items (item, before, many), generate_series(1, many) AS n,
     LATERAL (VALUES ('artist', before + n), ('genre', 1 + n % 40), ('studio', 1 + n % 300)) AS names (kind, place);
   INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount", "PlaybackPositionTicks", "Played")
   SELECT upper(md5('film' || n)::uuid::text), '00000000-0000-0000-0000-000023320004', 'film' || n, false, 1, n % 2, n % 2 = 0
   FROM generate_series(1, 5000) AS n;
   ANALYZE"#;

/// `None` when there is no PostgreSQL server to test on.
async fn filled() -> Option<(Database, UserEntity, TestDatabase)> {
    let held = TestServer::from_env()?.migrated().await;
    let db = held.open().await;
    let user = seed_user_with_defaults(&db, USER).await;
    held.execute(FILL).await;
    Some((db, user, held))
}

/// The plan for the binds of the statement, and the one for any.
async fn plans(db: &Database, statement: impl Fn() -> QueryBuilder<'static>) -> [String; 2] {
    let of_these = plan(db.pool(), statement().build()).await;
    let of_any = generic_plan(db.pool(), statement().build()).await;
    [of_these.join("\n"), of_any.join("\n")]
}

const NAMES: [(BaseItemKind, ItemValueType); 3] = [
    (BaseItemKind::MusicArtist, ItemValueType::Artist),
    (BaseItemKind::MusicGenre, ItemValueType::Genre),
    (BaseItemKind::Studio, ItemValueType::Studios),
];

/// A page of the artists, genres or studios of a user's libraries.
fn names(
    (kind, value): (BaseItemKind, ItemValueType),
    libraries: ScopedLibraries,
    top_parents: &[Uuid],
) -> QueryBuilder<'static> {
    let filter = InternalItemsQuery {
        limit: Some(50),
        ..InternalItemsQuery::default()
    };
    let scope = ByNameScope {
        filter: &filter,
        type_ints: &[i64::from(i32::from(value))],
        content_type_names: None,
        exclude_type_names: &[],
        media_types: &[],
        ancestors: &[],
        top_parents: &to_guid_strings(top_parents),
        libraries,
    };
    let kind = stored_type_name(kind).expect("a stored type");
    by_name_page_statement(&scope, kind, &by_name_outer_filter(&filter))
}

#[tokio::test]
async fn a_list_of_names_reads_no_other_librarys_names() {
    let Some((db, _, _held)) = filled().await else {
        return;
    };
    for of in NAMES {
        // From the library's 20 items to their names. The plan for any library would read
        // every name and every link, so the one of a user who has only this library, in a
        // request that does not name it, is good for its binds alone.
        let named = plans(&db, || names(of, ScopedLibraries::Named, &[VINYL])).await;
        let [allowed, _] = plans(&db, || names(of, ScopedLibraries::Other, &[VINYL])).await;
        for plan in named.iter().chain([&allowed]) {
            assert!(
                plan.contains(r#"("CleanName" = iv."CleanValue")"#) && !plan.contains("Seq Scan"),
                "{of:?}\n{plan}"
            );
        }
        // Of the whole server, from each name to the first item that has it.
        let all = [MUSIC, VINYL, FILMS];
        for plan in plans(&db, || names(of, ScopedLibraries::All, &all)).await {
            assert!(
                plan.contains(r#"("CleanValue" = bi_1."CleanName")"#) && !plan.contains("Seq Scan"),
                "{of:?}\n{plan}"
            );
        }
    }
}

#[tokio::test]
async fn a_folders_children_and_a_users_rows_are_looked_up() {
    let Some((db, user, _held)) = filled().await else {
        return;
    };
    // The items in the folder and those linked to it, each by an index.
    let children = InternalItemsQuery {
        parent_id: VINYL,
        ..InternalItemsQuery::default()
    };
    for plan in plans(&db, || build_query(&children, QueryShape::FullRows)).await {
        assert!(plan.contains("BitmapOr"), "{plan}");
    }
    // Each item the user has started, from the statement's list of them, then its row.
    let resume = InternalItemsQuery {
        user: Some(Arc::new(user)),
        is_resumable: Some(true),
        recursive: true,
        media_types: vec![MediaType::Video],
        top_parent_ids: vec![MUSIC, VINYL, FILMS],
        limit: Some(12),
        ..InternalItemsQuery::default()
    };
    for plan in plans(&db, || build_query(&resume, QueryShape::FullRows)).await {
        assert!(
            plan.contains(r#"Index Cond: ("Id" = progress."ItemId")"#),
            "{plan}"
        );
    }
}
