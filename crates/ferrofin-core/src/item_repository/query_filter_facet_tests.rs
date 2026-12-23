//! The legacy filter facets (`/Items/Filters`) read the genres and the tags of
//! the matching items in one statement driven from those items
//! ([`genres_and_tags_statement`]); before gl-2167 each type was its own
//! statement driven from every map row of the type ([`item_values_statement`],
//! which an ancestor scope and `/Items/Filters2`'s tags still run).
//!
//! The reference here is that per-type statement: the facets give its values in
//! its order under every scope the dialog is opened with, as each user sees it.

use super::*;
use crate::item_persistence_service::FerrofinItemPersistenceService;
use crate::latest_tv_repository::explain;
use crate::test_support::{
    fetch_item, grant_default_permissions, seed_child_item, seed_folder_item, seed_item_value,
    seed_library_over, seed_named_item, seed_named_user, seed_user_with_defaults, test_db,
};
use ferrofin_traits::persistence::ItemPersistenceService as _;

const MOVIES: Uuid = Uuid::from_u128(0x2167_0001);
const SHOWS: Uuid = Uuid::from_u128(0x2167_0002);
const MUSIC: Uuid = Uuid::from_u128(0x2167_0003);
const FOLDER: Uuid = Uuid::from_u128(0x2167_0010);
const IN_FOLDER: Uuid = Uuid::from_u128(0x2167_0011);
const MOVIE: Uuid = Uuid::from_u128(0x2167_0012);
const ADULT_MOVIE: Uuid = Uuid::from_u128(0x2167_0013);
const SERIES: Uuid = Uuid::from_u128(0x2167_0020);
const EPISODE: Uuid = Uuid::from_u128(0x2167_0021);
const SONG: Uuid = Uuid::from_u128(0x2167_0030);

/// Three libraries: movies (one in a folder, one beside it, one rated 18),
/// shows (a series and its episode) and music (a song). One clean genre is
/// spelled three ways, the smallest spelling on the rated movie and the
/// largest on the movie in the folder, so which spelling names it follows the
/// scope; the episode spells its series' genre in lower case; a movie carries
/// a genre and a tag of the same text; the song's tag is spelled only in lower
/// case, so the order of the values and of the clean values differ.
async fn seeded() -> Database {
    let db = test_db().await;
    for (library, name) in [(MOVIES, "Movies"), (SHOWS, "Shows"), (MUSIC, "Music")] {
        seed_named_item(&db, library, BaseItemKind::CollectionFolder, name).await;
    }
    seed_folder_item(&db, FOLDER, BaseItemKind::Folder, "Kids", None).await;
    seed_child_item(&db, IN_FOLDER, BaseItemKind::Movie, "In Folder", FOLDER).await;
    seed_named_item(&db, MOVIE, BaseItemKind::Movie, "Movie").await;
    seed_named_item(&db, ADULT_MOVIE, BaseItemKind::Movie, "Adult").await;
    seed_folder_item(&db, SERIES, BaseItemKind::Series, "Series", None).await;
    seed_child_item(&db, EPISODE, BaseItemKind::Episode, "Episode", SERIES).await;
    seed_named_item(&db, SONG, BaseItemKind::Audio, "Song").await;
    let persistence = FerrofinItemPersistenceService::new(db.clone());
    for (item, ancestor) in [(IN_FOLDER, FOLDER), (EPISODE, SERIES)] {
        persistence
            .set_ancestors(item, &[ancestor])
            .await
            .expect("ancestor row");
    }
    let mut rows = Vec::new();
    for (library, items) in [
        (MOVIES, &[FOLDER, IN_FOLDER, MOVIE, ADULT_MOVIE][..]),
        (SHOWS, &[SERIES, EPISODE][..]),
        (MUSIC, &[SONG][..]),
    ] {
        for id in items {
            let mut row = fetch_item(&db, *id).await;
            row.top_parent_id = Some(guid_to_db(library));
            if *id == ADULT_MOVIE {
                row.inherited_parental_rating_value = Some(18);
            }
            rows.push(row);
        }
    }
    persistence
        .save_items(&rows)
        .await
        .expect("put the items in their libraries");
    for (item, value_type, value) in [
        (IN_FOLDER, ItemValueType::Genre, "drama"),
        (IN_FOLDER, ItemValueType::Tags, "alpha"),
        (IN_FOLDER, ItemValueType::Tags, "Western"),
        (MOVIE, ItemValueType::Genre, "Drama"),
        (MOVIE, ItemValueType::Genre, "Western"),
        (MOVIE, ItemValueType::Tags, "Alpha"),
        (ADULT_MOVIE, ItemValueType::Genre, "DRAMA"),
        (ADULT_MOVIE, ItemValueType::Genre, "Horror"),
        (ADULT_MOVIE, ItemValueType::Tags, "Gore"),
        (SERIES, ItemValueType::Genre, "Comedy"),
        (SERIES, ItemValueType::Tags, "Sitcom"),
        (EPISODE, ItemValueType::Genre, "comedy"),
        (EPISODE, ItemValueType::Tags, "Pilot"),
        (SONG, ItemValueType::Genre, "Jazz"),
        (SONG, ItemValueType::Studios, "Label"),
        (SONG, ItemValueType::Tags, "live"),
    ] {
        seed_item_value(&db, item, value_type, value).await;
    }
    db
}

/// The users compared: none, one with the defaults, one with a parental limit
/// below the rated movie, one who may not open the music library, and one who
/// may open no library.
async fn users(db: &Database) -> Vec<(&'static str, Option<Arc<UserEntity>>)> {
    let mut seeded = Vec::new();
    for (n, name) in [
        (0x2167_0100, "all"),
        (0x2167_0101, "limited"),
        (0x2167_0102, "no music"),
        (0x2167_0103, "nothing"),
    ] {
        let id = Uuid::from_u128(n);
        seeded.push(seed_named_user(db, id, name).await);
        grant_default_permissions(db, id).await;
    }
    let [all, mut limited, no_music, nothing] =
        <[UserEntity; 4]>::try_from(seeded).expect("four users");
    limited.max_parental_rating_score = Some(12);
    for user in [&no_music, &nothing] {
        crate::user_entity_ext::set_permission(
            db,
            &user.id,
            PermissionKind::EnableAllFolders,
            false,
        )
        .await
        .expect("restrict the user");
    }
    // `nothing` enables no library.
    let enabled: Vec<String> = [MOVIES, SHOWS].iter().map(ToString::to_string).collect();
    crate::user_entity_ext::set_preference(
        db,
        &no_music.id,
        PreferenceKind::EnabledFolders,
        &enabled,
    )
    .await
    .expect("enable two libraries");
    vec![
        ("no user", None),
        ("all", Some(Arc::new(all))),
        ("parental limit", Some(Arc::new(limited))),
        ("no music", Some(Arc::new(no_music))),
        ("nothing", Some(Arc::new(nothing))),
    ]
}

/// The scopes the dialog is opened with, as the handler builds them: no
/// parent, a library (the `ParentId` as an ancestor, which the repository
/// rewrites to the library's top parents), a folder and a series (ancestor
/// scopes), each with and without an item type.
fn scopes() -> Vec<(&'static str, Vec<Uuid>, Vec<BaseItemKind>)> {
    vec![
        ("no parent", vec![], vec![]),
        ("no parent, movies", vec![], vec![BaseItemKind::Movie]),
        ("movies library", vec![MOVIES], vec![]),
        (
            "movies library, movies",
            vec![MOVIES],
            vec![BaseItemKind::Movie],
        ),
        (
            "shows library, series",
            vec![SHOWS],
            vec![BaseItemKind::Series],
        ),
        (
            "shows library, episodes",
            vec![SHOWS],
            vec![BaseItemKind::Episode],
        ),
        ("music library", vec![MUSIC], vec![]),
        ("a folder", vec![FOLDER], vec![]),
        ("a series", vec![SERIES], vec![]),
    ]
}

#[tokio::test]
async fn legacy_facets_match_the_per_type_statements_under_every_scope() {
    let db = seeded().await;
    let repository =
        FerrofinItemRepository::new(db.clone(), Arc::new(crate::ItemTypeLookup::new()));
    let mut seen = std::collections::BTreeMap::new();
    for (user_name, user) in users(&db).await {
        for (scope_name, ancestors, kinds) in scopes() {
            let filter = InternalItemsQuery {
                user: user.clone(),
                include_item_types: kinds,
                recursive: true,
                ancestor_ids: ancestors,
                ..InternalItemsQuery::default()
            };
            let facets = repository
                .get_query_filters_legacy(&filter)
                .await
                .expect("facets");
            // The reference: the per-type statement over the filter as the
            // facets resolve it.
            let rewritten = repository
                .top_parent_or_ancestor_scope(&filter)
                .await
                .expect("top parents");
            let filter = rewritten.as_ref().unwrap_or(&filter);
            let scoped = repository.resolve_views(filter).await.expect("views");
            let filter = scoped.as_ref().unwrap_or(filter);
            let mut reference = Vec::new();
            for value_type in [ItemValueType::Genre, ItemValueType::Tags] {
                let values: Vec<String> = item_values_statement(filter, value_type)
                    .build_query_scalar()
                    .fetch_all(db.pool())
                    .await
                    .expect("per-type values");
                reference.push(values);
            }
            let label = format!("{user_name}, {scope_name}");
            assert_eq!(
                vec![facets.genres.clone(), facets.tags.clone()],
                reference,
                "{label}"
            );
            seen.insert(label, (facets.genres, facets.tags));
        }
    }
    // The reference itself, where the scope changes the answer.
    let facets = |label: &str| seen[label].clone();
    let strings = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        facets("all, no parent"),
        (
            strings(&["Comedy", "DRAMA", "Horror", "Jazz", "Western"]),
            // BINARY order of the values, not of the clean values: `live`
            // sorts after every capitalised tag.
            strings(&["Alpha", "Gore", "Pilot", "Sitcom", "Western", "live"])
        )
    );
    // The rated movie is hidden, and with it the smallest spelling.
    assert_eq!(
        facets("parental limit, movies library"),
        (
            strings(&["Drama", "Western"]),
            strings(&["Alpha", "Western"])
        )
    );
    assert_eq!(
        facets("no music, no parent"),
        (
            strings(&["Comedy", "DRAMA", "Horror", "Western"]),
            strings(&["Alpha", "Gore", "Pilot", "Sitcom", "Western"])
        )
    );
    assert_eq!(facets("nothing, no parent"), (vec![], vec![]));
    assert_eq!(
        facets("all, a folder"),
        (strings(&["drama"]), strings(&["Western", "alpha"]))
    );
    assert_eq!(
        facets("all, a series"),
        (strings(&["comedy"]), strings(&["Pilot"]))
    );
    assert_eq!(
        facets("no user, shows library, series"),
        (strings(&["Comedy"]), strings(&["Sitcom"]))
    );
}

/// Upstream's `BaseItemRepositoryItemValueTests.GetQueryFiltersLegacy_GroupsAndFiltersItemValues`
/// (v12.4): one name per clean value (its smallest spelling), each facet only
/// its own type, only from the requested kinds.
#[tokio::test]
async fn legacy_facets_group_by_clean_value_and_keep_only_values_of_the_kinds() {
    let db = test_db().await;
    let repository =
        FerrofinItemRepository::new(db.clone(), Arc::new(crate::ItemTypeLookup::new()));
    let user = seed_user_with_defaults(&db, Uuid::from_u128(0x2167_0300)).await;
    let ids: Vec<_> = (0x2167_0301..0x2167_0304).map(Uuid::from_u128).collect();
    let (first, second, excluded) = (ids[0], ids[1], ids[2]);
    seed_named_item(&db, first, BaseItemKind::Movie, "First").await;
    seed_named_item(&db, second, BaseItemKind::Movie, "Second").await;
    seed_named_item(&db, excluded, BaseItemKind::Audio, "Excluded Audio").await;
    seed_library_over(&db, &ids).await;
    for (item, value_type, value) in [
        (first, ItemValueType::Tags, "Alpha"),
        (first, ItemValueType::Tags, "alpha"),
        (second, ItemValueType::Tags, "Beta"),
        (first, ItemValueType::Genre, "Genre Leak"),
        (excluded, ItemValueType::Tags, "Excluded Tag"),
        (excluded, ItemValueType::Genre, "Excluded Genre"),
    ] {
        seed_item_value(&db, item, value_type, value).await;
    }

    let filters = repository
        .get_query_filters_legacy(&InternalItemsQuery {
            user: Some(Arc::new(user)),
            include_item_types: vec![BaseItemKind::Movie],
            ..InternalItemsQuery::default()
        })
        .await
        .expect("filters");
    assert_eq!(filters.tags, ["Alpha", "Beta"]);
    assert_eq!(filters.genres, ["Genre Leak"]);
}

/// Plan pin for [`genres_and_tags_statement`]: the `CROSS JOIN` order holds,
/// the items first, reached exactly as [`years_and_ratings_statement`] reaches
/// them, then each item's map rows by `IX_ItemValuesMap_ItemId`, then each
/// value by its primary key. No scan of the map or of the values.
#[tokio::test]
async fn genres_and_tags_statement_walks_items_then_map_then_values() {
    let db = test_db().await;
    let user = seed_user_with_defaults(&db, Uuid::from_u128(0x2167_0200)).await;
    let libraries = [MOVIES, SHOWS];
    // Unscoped, one kind, a strict parent, one library, and a user scope
    // (`TopParentId IN (…)`) with a kind.
    for (kinds, parent, top_parent_ids, user) in [
        (vec![], Uuid::nil(), vec![], None),
        (vec![BaseItemKind::Movie], Uuid::nil(), vec![], None),
        (vec![BaseItemKind::Movie], FOLDER, vec![], None),
        (vec![], Uuid::nil(), vec![MOVIES], None),
        (
            vec![BaseItemKind::Series],
            Uuid::nil(),
            libraries.to_vec(),
            Some(Arc::new(user.clone())),
        ),
    ] {
        let filter = InternalItemsQuery {
            user,
            include_item_types: kinds,
            parent_id: parent,
            physical_children_only: !parent.is_nil(),
            top_parent_ids,
            ..InternalItemsQuery::default()
        };
        let plan = explain(&db, genres_and_tags_statement(&filter)).await;
        let years = explain(&db, years_and_ratings_statement(&filter)).await;
        let steps: Vec<&str> = plan.split(" | ").collect();
        let at = |prefix: &str| {
            steps
                .iter()
                .position(|d| d.starts_with(prefix))
                .unwrap_or_else(|| panic!("no {prefix}: {plan}"))
        };
        let item_reads = |plan: &str| -> Vec<String> {
            plan.split(" | ")
                .filter(|d| d.starts_with("SCAN bi") || d.starts_with("SEARCH bi "))
                .map(ToOwned::to_owned)
                .collect()
        };
        let (ivm, iv) = (at("SEARCH ivm "), at("SEARCH iv "));
        let bi = steps
            .iter()
            .position(|d| d.starts_with("SCAN bi") || d.starts_with("SEARCH bi "))
            .unwrap_or_else(|| panic!("no item read: {plan}"));
        assert!(bi < ivm && ivm < iv, "{plan}");
        assert_eq!(item_reads(&plan), item_reads(&years), "{plan}\n{years}");
        assert!(
            steps[ivm].contains("IX_ItemValuesMap_ItemId (ItemId=?)"),
            "{plan}"
        );
        assert!(steps[iv].ends_with("(ItemValueId=?)"), "{plan}");
        assert!(
            !steps
                .iter()
                .any(|d| d.starts_with("SCAN ivm") || d.starts_with("SCAN iv")),
            "{plan}"
        );
    }
}
