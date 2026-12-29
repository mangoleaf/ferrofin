//! [`SmartCollectionStore`] over the collection manager: what a SmartLists
//! create and save write, what the reads find, and the plan of the records
//! query.

use std::sync::Arc;

use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::smart_lists::{
    ProviderIdChange, SMART_LISTS_PROVIDER, SmartCollectionSave, SmartCollectionStore,
    SmartPlaylistCustomMetadata,
};
use uuid::Uuid;

use crate::test_support::{library_manager_over, seed_item, seed_provider_id, test_db};

use super::super::FerrofinCollectionManager;
use crate::linked_children_service::FerrofinLinkedChildrenService;
use crate::smart_list_repository::BOX_SET_RECORDS_SQL as RECORDS_SQL;

/// A collection manager over `db`, re-indexing through the real persistence
/// service, on a data directory that lives as long as the returned guard.
fn manager(db: &ferrofin_db::Database) -> (FerrofinCollectionManager, tempfile::TempDir) {
    let root = tempfile::tempdir().expect("tempdir");
    let mgr = FerrofinCollectionManager::new(
        db.clone(),
        library_manager_over(db.clone()),
        Arc::new(FerrofinLinkedChildrenService::new(db.clone())),
        crate::collection_manager::tests::test_paths_in(root.path()),
    )
    .with_item_persistence(Arc::new(
        crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone()),
    ));
    (mgr, root)
}

/// The box set's members, in order.
async fn members(db: &ferrofin_db::Database, id: Uuid) -> Vec<String> {
    crate::library_structure_repository::linked_children_in_order(db, id)
        .await
        .into_iter()
        .map(|(child, _)| child)
        .collect()
}

/// A column of the box set's row.
async fn column(db: &ferrofin_db::Database, id: Uuid, column: &str) -> Option<String> {
    crate::smart_list_repository::test_rows::column(db, id, column).await
}

/// The box set's provider id under `provider`.
async fn provider_id(db: &ferrofin_db::Database, id: Uuid, provider: &str) -> Option<String> {
    crate::smart_list_repository::test_rows::provider_value(db, id, provider).await
}

/// The box set's genre, studio and tag links, as `(type, value)`.
async fn item_values(db: &ferrofin_db::Database, id: Uuid) -> Vec<(i64, String)> {
    let mut values: Vec<(i64, String)> = crate::test_support::item_values(db, id)
        .await
        .into_iter()
        .map(|(kind, value)| (i64::from(kind), value))
        .collect();
    values.sort();
    values
}

/// A create makes a locked box set holding the items, tethered at creation
/// (upstream passes `IsLocked`, `ItemIdList` and `ProviderIds`).
#[tokio::test]
async fn a_create_is_locked_with_its_members_and_tether() {
    let db = test_db().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    seed_item(&db, a, BaseItemKind::Movie).await;
    seed_item(&db, b, BaseItemKind::Movie).await;
    let (mgr, _root) = manager(&db);

    let id = mgr
        .create_smart_collection("Picks [Smart]", &[b, a], Some("list-1"))
        .await
        .expect("create");

    assert_eq!(members(&db, id).await, vec![guid_to_db(b), guid_to_db(a)]);
    let record = mgr
        .smart_collection(id)
        .await
        .expect("read")
        .expect("found");
    assert_eq!(record.name, "Picks [Smart]");
    assert!(record.is_locked);
    assert_eq!(record.smart_list_id.as_deref(), Some("list-1"));

    let untethered = mgr
        .create_smart_collection("Loose", &[], None)
        .await
        .expect("create");
    let record = mgr
        .smart_collection(untethered)
        .await
        .expect("read")
        .expect("found");
    assert_eq!(record.smart_list_id, None);
    assert_eq!(members(&db, untethered).await, Vec::<String>::new());
}

/// A save sets every member it names at once: the members (each once), the
/// name, the lock, the tether, the Tmdb id removed, `DisplayOrder`, the
/// aggregate and the custom metadata.
#[tokio::test]
async fn a_save_writes_every_member_it_names() {
    let db = test_db().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    seed_item(&db, a, BaseItemKind::Movie).await;
    seed_item(&db, b, BaseItemKind::Episode).await;
    let (mgr, _root) = manager(&db);
    let id = mgr
        .create_smart_collection("Old", &[], None)
        .await
        .expect("create");
    seed_provider_id(&db, id, "Tmdb", "123").await;
    seed_provider_id(&db, id, "Imdb", "tt1").await;

    mgr.save_smart_collection(&SmartCollectionSave {
        id,
        name: Some("Best [Smart]".to_owned()),
        smart_list_id: ProviderIdChange::Set("list-2".to_owned()),
        is_locked: Some(false),
        remove_tmdb_id: true,
        display_order: Some("Default".to_owned()),
        items: Some(vec![a, b, a]),
        run_time_ticks: Some(42),
        genres: Some(vec!["Comedy".to_owned(), "Drama".to_owned()]),
        studios: Some(vec!["Studio".to_owned()]),
        rerate: true,
        custom: Some(SmartPlaylistCustomMetadata {
            sort_title: Some("Aardvark".to_owned()),
            overview: Some("The best".to_owned()),
            tags: Some(vec!["one".to_owned()]),
        }),
    })
    .await
    .expect("save");

    assert_eq!(members(&db, id).await, vec![guid_to_db(a), guid_to_db(b)]);
    let record = mgr
        .smart_collection(id)
        .await
        .expect("read")
        .expect("found");
    assert_eq!(record.name, "Best [Smart]");
    assert!(!record.is_locked);
    assert_eq!(record.smart_list_id.as_deref(), Some("list-2"));
    assert_eq!(provider_id(&db, id, "Tmdb").await, None);
    assert_eq!(provider_id(&db, id, "Imdb").await.as_deref(), Some("tt1"));
    assert_eq!(column(&db, id, "RunTimeTicks").await.as_deref(), Some("42"));
    assert_eq!(
        column(&db, id, "Genres").await.as_deref(),
        Some("Comedy|Drama")
    );
    assert_eq!(
        column(&db, id, "SortName").await.as_deref(),
        Some("aardvark")
    );
    assert_eq!(
        column(&db, id, "Overview").await.as_deref(),
        Some("The best")
    );
    let data = column(&db, id, "Data").await.unwrap_or_default();
    assert!(data.contains(r#""DisplayOrder":"Default""#), "{data}");
    assert_eq!(
        item_values(&db, id).await,
        vec![
            (2, "Comedy".to_owned()),
            (2, "Drama".to_owned()),
            (3, "Studio".to_owned()),
            (4, "one".to_owned()),
        ]
    );
}

/// What a save does not name stays; a removed tether is gone.
#[tokio::test]
async fn a_save_leaves_what_it_does_not_name_and_removes_the_tether() {
    let db = test_db().await;
    let a = Uuid::new_v4();
    seed_item(&db, a, BaseItemKind::Movie).await;
    let (mgr, _root) = manager(&db);
    let id = mgr
        .create_smart_collection("Kept", &[a], Some("abc"))
        .await
        .expect("create");
    mgr.save_smart_collection(&SmartCollectionSave {
        id,
        name: Some("Kept (mine)".to_owned()),
        ..SmartCollectionSave::default()
    })
    .await
    .expect("rename");
    let record = mgr
        .smart_collection(id)
        .await
        .expect("read")
        .expect("found");
    assert_eq!(record.name, "Kept (mine)");
    assert!(record.is_locked);
    assert_eq!(record.smart_list_id.as_deref(), Some("abc"));
    assert_eq!(members(&db, id).await, vec![guid_to_db(a)]);

    mgr.save_smart_collection(&SmartCollectionSave {
        id,
        smart_list_id: ProviderIdChange::Remove,
        is_locked: Some(false),
        ..SmartCollectionSave::default()
    })
    .await
    .expect("untether");
    let record = mgr
        .smart_collection(id)
        .await
        .expect("read")
        .expect("found");
    assert_eq!(record.smart_list_id, None);
    assert!(!record.is_locked);
    assert_eq!(members(&db, id).await, vec![guid_to_db(a)]);
}

/// The tethered collections are the box sets carrying the id, in any case;
/// a playlist with the same provider id is no collection, and a playlist is
/// no record.
#[tokio::test]
async fn the_tethered_collections_match_the_id_case_blind() {
    let db = test_db().await;
    let (mgr, _root) = manager(&db);
    let first = mgr
        .create_smart_collection("One", &[], Some("ABCDEF"))
        .await
        .expect("create");
    let second = mgr
        .create_smart_collection("Two", &[], Some("abcdef"))
        .await
        .expect("create");
    mgr.create_smart_collection("Three", &[], Some("other"))
        .await
        .expect("create");
    let playlist = Uuid::new_v4();
    seed_item(&db, playlist, BaseItemKind::Playlist).await;
    seed_provider_id(&db, playlist, SMART_LISTS_PROVIDER, "abcdef").await;

    let found: Vec<Uuid> = mgr
        .tethered_smart_collections("AbCdEf")
        .await
        .expect("tethered")
        .into_iter()
        .map(|r| r.id)
        .collect();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(found, expected);
    assert_eq!(mgr.tethered_smart_collections("").await.expect("none"), []);
    assert_eq!(mgr.smart_collection(playlist).await.expect("read"), None);
}

/// A save of a box set that is gone, or of an item that is no box set, is
/// not found.
#[tokio::test]
async fn a_save_of_a_missing_collection_is_not_found() {
    let db = test_db().await;
    let movie = Uuid::new_v4();
    seed_item(&db, movie, BaseItemKind::Movie).await;
    let (mgr, _root) = manager(&db);
    for id in [Uuid::new_v4(), movie] {
        let error = mgr
            .save_smart_collection(&SmartCollectionSave {
                id,
                ..SmartCollectionSave::default()
            })
            .await
            .expect_err("missing");
        assert!(
            matches!(error, ferrofin_traits::error::ServiceError::NotFound(_)),
            "{error:?}"
        );
    }
}

/// The records query reads each id and its provider id by primary key.
#[tokio::test]
async fn the_records_query_seeks_by_primary_key() {
    let db = test_db().await;
    if !ferrofin_db::test_support::is_sqlite(&db) {
        return;
    }
    let records =
        crate::latest_tv_repository::explain_sql(&db, RECORDS_SQL, &["[]", "p", "t"]).await;
    assert!(!records.contains("SCAN bi"), "{records}");
    assert!(!records.contains("SCAN bp"), "{records}");
    assert!(
        records.contains("sqlite_autoindex_BaseItems_1 (Id=?)"),
        "{records}"
    );
}

/// A SmartLists create awaits the box set's first refresh (the `FullRefresh`
/// a create with items owes) instead of queueing it, so the finalize save
/// that follows cannot be overwritten by it; an ordinary create queues it.
#[tokio::test]
async fn a_smart_create_awaits_its_first_refresh() {
    use ferrofin_traits::collections::{CollectionCreationOptions, CollectionManager};
    let db = test_db().await;
    let movie = Uuid::new_v4();
    seed_item(&db, movie, BaseItemKind::Movie).await;
    let refreshes = Arc::new(crate::collection_manager::tests::QueuedRefreshes::default());
    let (mgr, _root) = manager(&db);
    let mgr = mgr.with_providers(Arc::clone(&refreshes) as Arc<_>);
    let id = mgr
        .create_smart_collection("Box [Smart]", &[movie], Some("list"))
        .await
        .expect("create");
    assert_eq!(
        refreshes.take_full(),
        vec![(
            id,
            ferrofin_traits::providers::MetadataRefreshMode::FullRefresh,
            true
        )]
    );
    assert_eq!(refreshes.take(), Vec::new());

    let plain = mgr
        .create_collection(&CollectionCreationOptions {
            name: "Plain".to_owned(),
            item_id_list: vec![movie],
            ..CollectionCreationOptions::default()
        })
        .await
        .expect("create");
    let plain = Uuid::parse_str(&plain.id).expect("id");
    assert_eq!(refreshes.take_full(), Vec::new());
    assert_eq!(
        refreshes.take(),
        vec![(
            plain,
            ferrofin_traits::providers::MetadataRefreshMode::FullRefresh,
            true
        )]
    );
}
