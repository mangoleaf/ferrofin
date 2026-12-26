use std::sync::Arc;

use ferrofin_db::Database;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::MediaStreamType;
use ferrofin_traits::persistence::ItemPersistenceService as _;
use ferrofin_traits::smart_lists::{CatalogPerson, ContainerKind, SmartListCatalog};
use uuid::Uuid;

use super::{FerrofinSmartListCatalog, SMART_LISTS_PROVIDER};
use crate::smart_list_repository::test_rows::{self, Stream};
use crate::smart_list_repository::{
    CONTAINERS_SQL, descendants_sql, members_sql, provider_ids_sql,
};
use crate::test_support::{
    fetch_item, item_repository_over, save_item, seed_episode, seed_folder_item, seed_named_item,
    seed_provider_id, test_db,
};

fn catalog(db: &Database) -> FerrofinSmartListCatalog {
    FerrofinSmartListCatalog::new(
        db.clone(),
        item_repository_over(db.clone()),
        Arc::new(crate::people_repository::FerrofinPeopleRepository::new(
            db.clone(),
        )),
        Arc::new(crate::FerrofinMediaStreamRepository::new(db.clone())),
    )
}

async fn set_ancestors(db: &Database, item: Uuid, ancestors: &[Uuid]) {
    crate::FerrofinItemPersistenceService::new(db.clone())
        .set_ancestors(item, ancestors)
        .await
        .expect("set ancestors");
}

async fn link(db: &Database, parent: Uuid, order: i64, child: Uuid) {
    test_rows::link(db, parent, order, child).await;
}

/// SQLite's plan of `sql` with `binds` bound, as its `detail` lines; none on
/// PostgreSQL, whose planner these pins are not about.
async fn plan(db: &Database, sql: &str, binds: &[&str]) -> Option<Vec<String>> {
    if !ferrofin_db::test_support::is_sqlite(db) {
        return None;
    }
    let plan = crate::latest_tv_repository::explain_sql(db, sql, binds).await;
    Some(plan.split(" | ").map(str::to_owned).collect())
}

fn assert_steps(plan: &[String], steps: &[&str]) {
    for step in steps {
        assert!(plan.iter().any(|d| d == step), "{step} not in {plan:#?}");
    }
    assert!(
        !plan.iter().any(
            |d| d.starts_with("SCAN ") && !d.starts_with("SCAN CONSTANT")
                || d.contains("TEMP B-TREE")
        ),
        "{plan:#?}"
    );
}

/// Provider ids are read off the table's `(ItemId, ProviderId)` key, one seek
/// per item of the chunk.
#[tokio::test]
async fn provider_ids_seek_the_primary_key_per_item() {
    let db = test_db().await;
    let Some(plan) = plan(&db, &provider_ids_sql(4), &["a", "b", "c", "d"]).await else {
        return;
    };
    assert_steps(
        &plan,
        &["SEARCH BaseItemProviders USING INDEX sqlite_autoindex_BaseItemProviders_1 (ItemId=?)"],
    );
}

/// The descendants start from the ancestors' `ParentItemId` index and reach
/// each item by its key: never a scan of `BaseItems` by type, which would
/// read every episode of the library for one series.
#[tokio::test]
async fn descendants_start_from_the_ancestors_and_seek_each_item() {
    let db = test_db().await;
    let Some(plan) = plan(&db, &descendants_sql(2), &["type", "1", "a", "b"]).await else {
        return;
    };
    assert_steps(
        &plan,
        &[
            "SEARCH a USING INDEX IX_AncestorIds_ParentItemId (ParentItemId=?)",
            "SEARCH b USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)",
        ],
    );
}

/// The containers come off the `Type` index; a playlist's row and the
/// `SmartLists` provider id are each one key seek.
#[tokio::test]
async fn containers_read_the_type_and_seek_their_details() {
    let db = test_db().await;
    let Some(plan) = plan(&db, CONTAINERS_SQL, &["type", SMART_LISTS_PROVIDER]).await else {
        return;
    };
    assert!(
        plan.iter()
            .any(|d| d.starts_with("SEARCH bi USING ") && d.ends_with("(Type=?)")),
        "{plan:#?}"
    );
    assert_steps(
        &plan,
        &[
            "SEARCH p USING INDEX sqlite_autoindex_FerrofinPlaylists_1 (PlaylistId=?) LEFT-JOIN",
            "SEARCH sl USING INDEX sqlite_autoindex_BaseItemProviders_1 (ItemId=? AND ProviderId=?) LEFT-JOIN",
        ],
    );
}

/// The members are read in each container's `SortOrder` straight off the
/// primary key: no sort step.
#[tokio::test]
async fn members_come_in_order_off_the_primary_key() {
    let db = test_db().await;
    let Some(plan) = plan(&db, &members_sql(2), &["a", "b"]).await else {
        return;
    };
    assert_steps(
        &plan,
        &["SEARCH LinkedChildren USING INDEX sqlite_autoindex_LinkedChildren_1 (ParentId=?)"],
    );
}

#[tokio::test]
async fn items_and_provider_ids_come_back_for_the_ids_that_exist() {
    let db = test_db().await;
    let movie = Uuid::new_v4();
    let other = Uuid::new_v4();
    seed_named_item(&db, movie, BaseItemKind::Movie, "Alien").await;
    seed_named_item(&db, other, BaseItemKind::Movie, "Aliens").await;
    seed_provider_id(&db, movie, "Imdb", "tt0078748").await;
    seed_provider_id(&db, movie, "Tmdb", "348").await;
    let catalog = catalog(&db);

    let missing = Uuid::new_v4();
    let rows = catalog.items(&[movie, missing]).await.expect("items");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name.as_deref(), Some("Alien"));

    let providers = catalog
        .provider_ids(&[movie, other, missing])
        .await
        .expect("provider ids");
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[&movie]["Imdb"], "tt0078748");
    assert_eq!(providers[&movie]["Tmdb"], "348");
    assert_eq!(catalog.items(&[]).await.expect("none").len(), 0);
}

#[tokio::test]
async fn people_come_in_credit_order_with_their_roles() {
    let db = test_db().await;
    let movie = Uuid::new_v4();
    seed_named_item(&db, movie, BaseItemKind::Movie, "Alien").await;
    for (id, name, kind) in [
        ("p1", "Sigourney Weaver", "Actor"),
        ("p2", "Ridley Scott", "Director"),
    ] {
        test_rows::person(&db, id, name, kind).await;
    }
    for (person, role, order) in [("p2", "", 1_i64), ("p1", "Ripley", 0)] {
        test_rows::credit(&db, movie, person, role, order).await;
    }
    let people = catalog(&db).people(&[movie]).await.expect("people");
    assert_eq!(
        people[&movie],
        vec![
            CatalogPerson {
                name: "Sigourney Weaver".into(),
                person_type: Some("Actor".into()),
                role: Some("Ripley".into()),
            },
            CatalogPerson {
                name: "Ridley Scott".into(),
                person_type: Some("Director".into()),
                role: Some(String::new()),
            },
        ]
    );
}

#[tokio::test]
async fn media_streams_come_in_stream_order_as_dtos() {
    let db = test_db().await;
    let movie = Uuid::new_v4();
    seed_named_item(&db, movie, BaseItemKind::Movie, "Alien").await;
    for (index, kind, language, height) in [
        (1_i64, 1_i64, None, Some(1080_i64)),
        (0, 0, Some("eng"), None),
    ] {
        let stream = Stream {
            index,
            kind,
            language,
            height,
            is_default: true,
            aspect_ratio: Some("16:9"),
        };
        test_rows::stream(&db, movie, &stream).await;
    }
    let streams = catalog(&db).media_streams(&[movie]).await.expect("streams");
    let streams = &streams[&movie];
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0].stream_type, MediaStreamType::Audio);
    assert_eq!(streams[1].stream_type, MediaStreamType::Video);
    assert_eq!(streams[0].language.as_deref(), Some("eng"));
    assert_eq!(streams[1].height, Some(1080));
    assert!(streams[0].is_default);
}

/// The read rewrites an ISO 639-2/B language to its /T code, as Jellyfin's
/// `MediaStreamRepository.Map` does, so a stored `ger` is read as `deu` (what
/// the language rules and the stream-language prefilter compare against); a
/// code without a distinct /T form is kept.
#[tokio::test]
async fn media_stream_languages_are_read_as_their_iso_639_2_t_codes() {
    let db = test_db().await;
    let movie = Uuid::new_v4();
    seed_named_item(&db, movie, BaseItemKind::Movie, "Das Boot").await;
    for (index, kind, language) in [(0_i64, 0_i64, "ger"), (1, 2, "fre"), (2, 0, "eng")] {
        let stream = Stream {
            index,
            kind,
            language: Some(language),
            height: None,
            is_default: false,
            aspect_ratio: None,
        };
        test_rows::stream(&db, movie, &stream).await;
    }
    let localized = catalog(&db).with_localization(Arc::new(
        crate::localization_manager::LocalizationManager::default(),
    ));
    let streams = localized.media_streams(&[movie]).await.expect("streams");
    let languages: Vec<_> = streams[&movie]
        .iter()
        .map(|s| s.language.as_deref())
        .collect();
    assert_eq!(languages, [Some("deu"), Some("fra"), Some("eng")]);
}

/// Episodes at any depth below each series come back paired with it, other
/// types never, and virtual (missing) episodes only when asked for.
#[tokio::test]
async fn descendants_pair_each_ancestor_with_its_items_of_the_kind() {
    let db = test_db().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    seed_folder_item(&db, first, BaseItemKind::Series, "First", None).await;
    seed_folder_item(&db, second, BaseItemKind::Series, "Second", None).await;
    let season = Uuid::new_v4();
    seed_folder_item(&db, season, BaseItemKind::Season, "Season 1", Some(first)).await;
    set_ancestors(&db, season, &[first]).await;
    let (real, missing, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    seed_episode(&db, real, "first", 1, 1, false, None).await;
    seed_episode(&db, missing, "first", 1, 2, true, None).await;
    seed_episode(&db, other, "second", 1, 1, false, None).await;
    set_ancestors(&db, real, &[season, first]).await;
    set_ancestors(&db, missing, &[season, first]).await;
    set_ancestors(&db, other, &[second]).await;
    let catalog = catalog(&db);

    let mut all: Vec<(Uuid, Uuid)> = catalog
        .descendants(&[first, second], BaseItemKind::Episode, false)
        .await
        .expect("descendants")
        .into_iter()
        .map(|(ancestor, row)| (ancestor, Uuid::parse_str(&row.id).expect("id")))
        .collect();
    all.sort();
    let mut expected = vec![(first, real), (first, missing), (second, other)];
    expected.sort();
    assert_eq!(all, expected);

    let present: Vec<Uuid> = catalog
        .descendants(&[first], BaseItemKind::Episode, true)
        .await
        .expect("descendants")
        .into_iter()
        .map(|(_, row)| Uuid::parse_str(&row.id).expect("id"))
        .collect();
    assert_eq!(present, vec![real]);

    let seasons = catalog
        .descendants(&[first], BaseItemKind::Season, false)
        .await
        .expect("seasons");
    assert_eq!(seasons.len(), 1);
    assert_eq!(seasons[0].1.name.as_deref(), Some("Season 1"));
}

/// Box sets and playlists come with their members in order; a playlist's
/// owner and open access come from `FerrofinPlaylists`, or from its `Data`
/// when no boot has imported it, and a SmartLists-made one carries its list
/// id.
#[tokio::test]
async fn containers_carry_members_access_and_the_smart_list_tether() {
    let db = test_db().await;
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for (id, name) in [(a, "A"), (b, "B"), (c, "C")] {
        seed_named_item(&db, id, BaseItemKind::Movie, name).await;
    }
    let boxset = Uuid::new_v4();
    seed_folder_item(&db, boxset, BaseItemKind::BoxSet, "Alien Collection", None).await;
    link(&db, boxset, 0, b).await;
    link(&db, boxset, 1, a).await;

    let owner = Uuid::new_v4();
    let imported = Uuid::new_v4();
    seed_folder_item(&db, imported, BaseItemKind::Playlist, "Mine", None).await;
    test_rows::open_playlist_owner(&db, imported, owner).await;
    link(&db, imported, 0, c).await;
    seed_provider_id(&db, imported, SMART_LISTS_PROVIDER, "list-1").await;

    let legacy = Uuid::new_v4();
    seed_folder_item(&db, legacy, BaseItemKind::Playlist, "Legacy", None).await;
    let mut row = fetch_item(&db, legacy).await;
    row.data = Some(format!(r#"{{"OwnerUserId":"{owner}","OpenAccess":false}}"#));
    save_item(&db, &row).await;

    let catalog = catalog(&db);
    let boxsets = catalog
        .containers(ContainerKind::BoxSet)
        .await
        .expect("box sets");
    assert_eq!(boxsets.len(), 1);
    assert_eq!(boxsets[0].name, "Alien Collection");
    assert_eq!(boxsets[0].member_ids, vec![b, a]);
    assert_eq!(boxsets[0].owner_user_id, None);
    assert!(!boxsets[0].open_access);
    assert_eq!(boxsets[0].smart_list_id, None);

    let mut playlists = catalog
        .containers(ContainerKind::Playlist)
        .await
        .expect("playlists");
    playlists.sort_by(|x, y| x.name.cmp(&y.name));
    assert_eq!(playlists.len(), 2);
    let (legacy_list, mine) = (&playlists[0], &playlists[1]);
    assert_eq!(mine.owner_user_id, Some(owner));
    assert!(mine.open_access);
    assert_eq!(mine.smart_list_id.as_deref(), Some("list-1"));
    assert_eq!(mine.member_ids, vec![c]);
    assert_eq!(legacy_list.owner_user_id, Some(owner));
    assert!(!legacy_list.open_access);
    assert_eq!(legacy_list.member_ids, Vec::<Uuid>::new());
}

#[test]
fn a_playlist_data_blob_without_access_fields_is_unowned_and_closed() {
    assert_eq!(super::playlist_access_from_data(None), (None, false));
    assert_eq!(
        super::playlist_access_from_data(Some("not json")),
        (None, false)
    );
    assert_eq!(
        super::playlist_access_from_data(Some(
            r#"{"OwnerUserId":"00000000-0000-0000-0000-000000000000","OpenAccess":true}"#
        )),
        (None, true)
    );
}

#[tokio::test]
async fn alternate_versions_are_the_rows_naming_each_primary() {
    let db = test_db().await;
    let primary = Uuid::new_v4();
    let version = Uuid::new_v4();
    let lone = Uuid::new_v4();
    seed_named_item(&db, primary, BaseItemKind::Movie, "Alita").await;
    seed_named_item(&db, version, BaseItemKind::Movie, "Alita").await;
    seed_named_item(&db, lone, BaseItemKind::Movie, "Lone").await;
    let mut row = fetch_item(&db, version).await;
    row.primary_version_id = Some(guid_to_db(primary));
    save_item(&db, &row).await;
    let catalog = catalog(&db);

    let versions = catalog
        .alternate_versions(&[primary, lone])
        .await
        .expect("alternate versions");
    assert_eq!(versions.len(), 1, "a video without versions is absent");
    let ids: Vec<Uuid> = versions[&primary]
        .iter()
        .filter_map(|r| Uuid::parse_str(&r.id).ok())
        .collect();
    assert_eq!(ids, [version]);
    assert!(
        catalog
            .alternate_versions(&[])
            .await
            .expect("none")
            .is_empty()
    );
}
