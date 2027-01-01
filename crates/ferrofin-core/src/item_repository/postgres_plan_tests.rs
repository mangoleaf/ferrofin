//! What PostgreSQL reads for the statements whose text tells it how: lists of names beside
//! 20,000 artists, a folder's children, what a user can resume, a library's newest rows, and a search.
//! Without that text each of these plans is another one, with the statement's binds or with any.
//!
//! Needs the server that `FERROFIN_TEST_DATABASE_URL` names, and returns early without it.

use ferrofin_db::test_support::postgres::{TestDatabase, TestServer, generic_plan, plan};
use ferrofin_model::data::MediaType;
use ferrofin_traits::library::SearchProviderQuery;

use super::*;
use crate::test_support::seed_user_with_defaults;
use crate::translate_query::{DEFAULT_SEARCH_LIMIT, build_query, build_search_provider_query};

const MUSIC: Uuid = Uuid::from_u128(0x2332_0001);
const VINYL: Uuid = Uuid::from_u128(0x2332_0002);
const FILMS: Uuid = Uuid::from_u128(0x2332_0003);
const MORE_FILMS: Uuid = Uuid::from_u128(0x2332_0004);
const USER: Uuid = Uuid::from_u128(0x2332_0009);

/// 20,000 tracks in one library and 20 in another, each with an artist of its own, one of
/// 40 genres and one of 300 studios. And 5,000 films in each of two libraries, all watched in
/// the first, half of them not to the end. Each item has a date of its own and is of one of
/// 256 shows. One of 2,000 people is in each film of the first library.
const FILL: &str = r#"
   WITH items (id, type, name, top, media) AS (
     SELECT '00000000-0000-0000-0000-00002332000' || n, 'Folder', 'library' || n, NULL, NULL FROM generate_series(1, 4) AS n
     UNION ALL SELECT upper(md5(kind || n)::uuid::text), type, kind || n, '00000000-0000-0000-0000-00002332000' || top, media
     FROM (VALUES ('track', 'Audio.Audio', 1, 'Audio', 20000), ('vinyl', 'Audio.Audio', 2, 'Audio', 20), ('film', 'Movies.Movie', 3, 'Video', 5000), ('movie', 'Movies.Movie', 4, 'Video', 5000),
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
   SELECT upper(md5('film' || n)::uuid::text), '00000000-0000-0000-0000-000023320009', 'film' || n, false, 1, n % 2, n % 2 = 0
   FROM generate_series(1, 5000) AS n;
   INSERT INTO "Peoples" ("Id", "Name") SELECT 'person' || n, 'person' || n FROM generate_series(1, 2000) AS n;
   INSERT INTO "PeopleBaseItemMap" ("ItemId", "PeopleId", "Role")
   SELECT upper(md5('film' || n)::uuid::text), 'person' || (1 + n % 2000), '' FROM generate_series(1, 5000) AS n;
   UPDATE "BaseItems" SET "DateCreated" = "Id", "SeriesName" = substr("Id", 1, 2);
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
    // The same for a listing that is not recursive: whole rows, which Ferrofin sorts itself.
    let children = || crate::translate_query::build_folder_children_query(FILMS, &[], true);
    for plan in plans(&db, children).await {
        assert!(plan.contains(r#""IX_BaseItems_ParentId""#), "{plan}");
        assert!(!plan.contains("Sort Key"), "{plan}");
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

#[tokio::test]
async fn the_newest_rows_are_read_in_order() {
    let Some((db, user, _held)) = filled().await else {
        return;
    };
    let filter = InternalItemsQuery {
        user: Some(Arc::new(user)),
        is_played: Some(false),
        is_virtual_item: Some(false),
        media_types: vec![MediaType::Video],
        top_parent_ids: vec![FILMS, MORE_FILMS],
        limit: Some(16),
        ..InternalItemsQuery::default()
    };
    let films = || crate::translate_query::build_latest_movies_query(&filter, false);
    let shows = || crate::translate_query::build_newest_series_rows_query(&filter).expect("a few");
    let first = |mut statement: QueryBuilder<'static>| {
        statement.push(" LIMIT (SELECT 1024)");
        statement
    };
    let films = plans(&db, || first(films())).await;
    for plan in films.iter().chain(&plans(&db, || first(shows())).await) {
        // The rows of one date are sorted by the second key (`Incremental Sort`), no others.
        let step = |line: &str| line.trim_start_matches([' ', '-', '>']).to_owned();
        assert!(!plan.lines().any(|line| step(line) == "Sort"), "{plan}");
        let walks = plan.lines().filter(|line| {
            step(line).starts_with("Index Scan Backward using")
                && line.contains("_IsVirtualItem_DateCreated")
        });
        assert_eq!(walks.count(), 2, "one a library: {plan}");
    }
}

#[tokio::test]
async fn a_search_tests_the_names_it_finds() {
    let Some((db, _, _held)) = filled().await else {
        return;
    };
    // A user who may not see every library, so a studio needs an item in one of theirs.
    let access = InternalItemsQuery {
        user_has_content_restrictions: true,
        include_items_by_name: Some(true),
        top_parent_ids: vec![MUSIC, VINYL, FILMS],
        ..InternalItemsQuery::default()
    };
    // A term that many names have: for a rare one PostgreSQL looks the names up by itself.
    let query = SearchProviderQuery {
        search_term: "a".to_owned(),
        ..SearchProviderQuery::default()
    };
    let search = || build_search_provider_query(&query, "a", Some(&access), DEFAULT_SEARCH_LIMIT);
    for plan in plans(&db, search).await {
        // One lookup for each kind: people by their name, the others by the clean one.
        let lookups = plan.lines().filter(|line| {
            line.contains("Index Cond")
                && (line.contains(r#"= bi."Name")"#) || line.contains(r#"= bi."CleanName")"#))
        });
        assert_eq!(lookups.count(), 5, "{plan}");
    }
}

/// jellyfin-web's video search names a media type and excludes films and episodes. Its
/// statement names the kinds a video can be instead, so PostgreSQL looks those kinds up,
/// where it read each of the 10,000 films to find it was one (gl-2359). The plan for any
/// binds may still cross that lookup with the index of the media type.
#[tokio::test]
async fn a_video_search_reads_no_film() {
    let Some((db, _, _held)) = filled().await else {
        return;
    };
    let exclude_item_types = vec![
        BaseItemKind::Movie,
        BaseItemKind::Episode,
        BaseItemKind::TvChannel,
    ];
    let access = InternalItemsQuery {
        exclude_item_types: exclude_item_types.clone(),
        include_items_by_name: Some(true),
        top_parent_ids: vec![MUSIC, VINYL, FILMS, MORE_FILMS],
        ..InternalItemsQuery::default()
    };
    let query = SearchProviderQuery {
        search_term: "a".to_owned(),
        exclude_item_types,
        media_types: vec![MediaType::Video],
        ..SearchProviderQuery::default()
    };
    let search = || build_search_provider_query(&query, "a", Some(&access), DEFAULT_SEARCH_LIMIT);
    let [of_these, of_any] = plans(&db, search).await;
    // The plan for these binds shows the list: a kind the by-name scope does not name.
    let sought = r#"Index Cond: ("Type" = ANY ('{MediaBrowser.Controller.Entities.MusicVideo,"#;
    assert!(
        of_these.lines().any(|line| line.contains(sought)),
        "{of_these}"
    );
    for plan in [of_these, of_any] {
        let by_kind = |line: &str| line.contains(r#"Index Cond: ("Type" = ANY"#);
        assert!(plan.lines().any(by_kind), "{plan}");
        assert!(!plan.contains(r#"Seq Scan on "BaseItems" bi"#), "{plan}");
    }
}
