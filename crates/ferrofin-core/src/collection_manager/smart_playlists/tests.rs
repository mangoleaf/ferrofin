//! [`SmartPlaylistStore`] over the playlist manager: what a SmartLists save
//! writes, what the reads find, and the plans of their queries.

use std::sync::Arc;

use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::{BaseItemKind, MediaType};
use ferrofin_traits::collections::PlaylistManager;
use ferrofin_traits::smart_lists::{
    ProviderIdChange, SMART_LISTS_PROVIDER, SmartPlaylistCustomMetadata, SmartPlaylistSave,
    SmartPlaylistStore,
};
use uuid::Uuid;

use crate::test_support::{
    item_repository_over, library_manager_over, seed_item, seed_named_user, seed_provider_id,
    test_db,
};

use super::super::FerrofinPlaylistManager;
use crate::smart_list_repository::{
    PLAYLIST_RECORDS_SQL as RECORDS_SQL, REMOVE_PROVIDER_SQL, TETHERED_CONTAINERS_SQL, TETHERED_SQL,
};

/// A playlist manager over `db` with the playlists folder startup makes,
/// re-indexing through the real persistence service, on a data directory
/// that lives as long as the returned guard.
async fn manager(db: &ferrofin_db::Database) -> (FerrofinPlaylistManager, tempfile::TempDir) {
    let root = tempfile::tempdir().expect("tempdir");
    let mgr = FerrofinPlaylistManager::new(
        db.clone(),
        library_manager_over(db.clone()),
        item_repository_over(db.clone()),
        crate::collection_manager::tests::test_paths_in(root.path()),
    )
    .with_item_persistence(Arc::new(
        crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone()),
    ));
    crate::collection_manager::tests::provision_root_folder(db, &mgr.paths).await;
    (mgr, root)
}

/// The playlist's entries, in order.
async fn entries(db: &ferrofin_db::Database, playlist: Uuid) -> Vec<String> {
    crate::library_structure_repository::linked_children_in_order(db, playlist)
        .await
        .into_iter()
        .map(|(child, _)| child)
        .collect()
}

/// A column of the playlist's row.
async fn column(db: &ferrofin_db::Database, playlist: Uuid, column: &str) -> Option<String> {
    crate::smart_list_repository::test_rows::column(db, playlist, column).await
}

/// The playlist's genre, studio and tag links, as `(type, value)`.
async fn item_values(db: &ferrofin_db::Database, playlist: Uuid) -> Vec<(i64, String)> {
    let mut values: Vec<(i64, String)> = crate::test_support::item_values(db, playlist)
        .await
        .into_iter()
        .map(|(kind, value)| (i64::from(kind), value))
        .collect();
    values.sort();
    values
}

/// A save sets every member it names at once: the entries as given (a
/// folder stays one entry, a repeat stays), the owner, open access, the
/// provider id, the media type, the aggregate and the custom metadata; and
/// the record reads them back.
#[tokio::test]
async fn a_save_writes_every_member_it_names() {
    let db = test_db().await;
    let (owner, other) = (Uuid::new_v4(), Uuid::new_v4());
    seed_named_user(&db, owner, "owner").await;
    seed_named_user(&db, other, "other").await;
    let (a, folder) = (Uuid::new_v4(), Uuid::new_v4());
    seed_item(&db, a, BaseItemKind::Movie).await;
    seed_item(&db, folder, BaseItemKind::Folder).await;
    let (mgr, _root) = manager(&db).await;
    let id = mgr
        .create_smart_playlist("Picks [Smart]", owner, false)
        .await
        .expect("create");

    mgr.save_smart_playlist(&SmartPlaylistSave {
        id,
        name: Some("Best [Smart]".to_owned()),
        owner_user_id: Some(other),
        open_access: Some(true),
        smart_list_id: ProviderIdChange::Set("list-1".to_owned()),
        media_type: Some(MediaType::Video),
        items: Some(vec![a, folder, a]),
        run_time_ticks: Some(42),
        genres: Some(vec!["Drama".to_owned(), "Comedy".to_owned()]),
        studios: Some(vec!["Studio".to_owned()]),
        rerate: true,
        custom: Some(SmartPlaylistCustomMetadata {
            sort_title: Some("Aardvark".to_owned()),
            overview: Some("The best".to_owned()),
            tags: Some(vec!["one".to_owned(), "two".to_owned()]),
        }),
    })
    .await
    .expect("save");

    assert_eq!(
        entries(&db, id).await,
        vec![guid_to_db(a), guid_to_db(folder), guid_to_db(a)]
    );
    let record = mgr.smart_playlist(id).await.expect("read").expect("found");
    assert_eq!(record.name, "Best [Smart]");
    assert_eq!(record.owner_user_id, Some(other));
    assert!(record.open_access);
    assert_eq!(record.smart_list_id.as_deref(), Some("list-1"));
    assert!(!record.is_locked);
    assert_eq!(column(&db, id, "MediaType").await.as_deref(), Some("Video"));
    assert_eq!(column(&db, id, "RunTimeTicks").await.as_deref(), Some("42"));
    assert_eq!(
        column(&db, id, "Genres").await.as_deref(),
        Some("Drama|Comedy")
    );
    assert_eq!(column(&db, id, "Studios").await.as_deref(), Some("Studio"));
    assert_eq!(
        column(&db, id, "ForcedSortName").await.as_deref(),
        Some("Aardvark")
    );
    // The sort title decides the sort name, as the C# setter makes it.
    assert_eq!(
        column(&db, id, "SortName").await.as_deref(),
        Some("aardvark")
    );
    assert_eq!(
        column(&db, id, "Overview").await.as_deref(),
        Some("The best")
    );
    assert_eq!(column(&db, id, "Tags").await.as_deref(), Some("one|two"));
    let data = column(&db, id, "Data").await.unwrap_or_default();
    assert!(data.contains(r#""PlaylistMediaType":"Video""#), "{data}");
    assert!(data.contains(r#""OpenAccess":true"#), "{data}");
    assert_eq!(
        item_values(&db, id).await,
        vec![
            (2, "Comedy".to_owned()),
            (2, "Drama".to_owned()),
            (3, "Studio".to_owned()),
            (4, "one".to_owned()),
            (4, "two".to_owned()),
        ]
    );
    // The access the playlist manager decides follows the new owner.
    assert!(
        mgr.get_playlist_access(id, other)
            .await
            .expect("access")
            .open_access
    );
}

/// What a save does not name stays: the entries, the provider id, the
/// owner and the metadata; and a removed provider id is gone.
#[tokio::test]
async fn a_save_leaves_what_it_does_not_name_and_removes_the_tether() {
    let db = test_db().await;
    let owner = Uuid::new_v4();
    seed_named_user(&db, owner, "owner").await;
    let track = Uuid::new_v4();
    seed_item(&db, track, BaseItemKind::Audio).await;
    let (mgr, _root) = manager(&db).await;
    let id = mgr
        .create_smart_playlist("Mix", owner, false)
        .await
        .expect("create");
    mgr.save_smart_playlist(&SmartPlaylistSave {
        id,
        smart_list_id: ProviderIdChange::Set("abc".to_owned()),
        items: Some(vec![track]),
        ..SmartPlaylistSave::default()
    })
    .await
    .expect("first save");
    mgr.save_smart_playlist(&SmartPlaylistSave {
        id,
        name: Some("Mix (kept)".to_owned()),
        ..SmartPlaylistSave::default()
    })
    .await
    .expect("rename");
    assert_eq!(entries(&db, id).await, vec![guid_to_db(track)]);
    let record = mgr.smart_playlist(id).await.expect("read").expect("found");
    assert_eq!(record.name, "Mix (kept)");
    assert_eq!(record.owner_user_id, Some(owner));
    assert_eq!(record.smart_list_id.as_deref(), Some("abc"));

    mgr.save_smart_playlist(&SmartPlaylistSave {
        id,
        smart_list_id: ProviderIdChange::Remove,
        ..SmartPlaylistSave::default()
    })
    .await
    .expect("untether");
    let record = mgr.smart_playlist(id).await.expect("read").expect("found");
    assert_eq!(record.smart_list_id, None);
    assert_eq!(entries(&db, id).await, vec![guid_to_db(track)]);
}

/// The tethered playlists are the playlists carrying the id, in any case;
/// an item of another kind with the same provider id is no playlist.
#[tokio::test]
async fn the_tethered_playlists_match_the_id_case_blind() {
    let db = test_db().await;
    let owner = Uuid::new_v4();
    seed_named_user(&db, owner, "owner").await;
    let (mgr, _root) = manager(&db).await;
    let first = mgr
        .create_smart_playlist("One", owner, false)
        .await
        .expect("create");
    let second = mgr
        .create_smart_playlist("Two", owner, true)
        .await
        .expect("create");
    let untethered = mgr
        .create_smart_playlist("Three", owner, false)
        .await
        .expect("create");
    seed_provider_id(&db, first, SMART_LISTS_PROVIDER, "ABCDEF").await;
    seed_provider_id(&db, second, SMART_LISTS_PROVIDER, "abcdef").await;
    seed_provider_id(&db, untethered, SMART_LISTS_PROVIDER, "other").await;
    let movie = Uuid::new_v4();
    seed_item(&db, movie, BaseItemKind::Movie).await;
    seed_provider_id(&db, movie, SMART_LISTS_PROVIDER, "abcdef").await;

    let mut found: Vec<Uuid> = mgr
        .tethered_smart_playlists("AbCdEf")
        .await
        .expect("tethered")
        .into_iter()
        .map(|r| r.id)
        .collect();
    found.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(found, expected);
    assert_eq!(mgr.tethered_smart_playlists("").await.expect("none"), []);
    assert_eq!(mgr.smart_playlist(movie).await.expect("read"), None);
}

/// The tethered containers are every playlist and box set carrying a
/// `SmartLists` provider id, with a playlist's owner; an untethered
/// playlist and a tethered item of another kind are not among them.
#[tokio::test]
async fn the_tethered_containers_are_the_playlists_and_box_sets_with_a_tether() {
    let db = test_db().await;
    let owner = Uuid::new_v4();
    seed_named_user(&db, owner, "owner").await;
    let (mgr, _root) = manager(&db).await;
    let playlist = mgr
        .create_smart_playlist("One", owner, false)
        .await
        .expect("create");
    let untethered = mgr
        .create_smart_playlist("Two", owner, false)
        .await
        .expect("create");
    seed_provider_id(&db, playlist, SMART_LISTS_PROVIDER, "abc").await;
    let box_set = Uuid::new_v4();
    seed_item(&db, box_set, BaseItemKind::BoxSet).await;
    seed_provider_id(&db, box_set, SMART_LISTS_PROVIDER, "def").await;
    let movie = Uuid::new_v4();
    seed_item(&db, movie, BaseItemKind::Movie).await;
    seed_provider_id(&db, movie, SMART_LISTS_PROVIDER, "ghi").await;

    let found: Vec<_> = mgr
        .tethered_containers()
        .await
        .expect("containers")
        .into_iter()
        .map(|c| (c.id, c.kind, c.name, c.owner_user_id, c.smart_list_id))
        .collect();
    let mut expected = vec![
        (
            playlist,
            BaseItemKind::Playlist,
            "One".to_owned(),
            Some(owner),
            "abc".to_owned(),
        ),
        (
            box_set,
            BaseItemKind::BoxSet,
            String::new(),
            None,
            "def".to_owned(),
        ),
    ];
    expected.sort_by_key(|c| c.0);
    assert_eq!(found, expected);
    assert!(!found.iter().any(|c| c.0 == untethered || c.0 == movie));
}

/// A delete takes the playlist's row and its folder; a second is no error.
#[tokio::test]
async fn a_delete_takes_the_row_and_the_folder() {
    let db = test_db().await;
    let owner = Uuid::new_v4();
    seed_named_user(&db, owner, "owner").await;
    let (mgr, root) = manager(&db).await;
    let id = mgr
        .create_smart_playlist("Gone", owner, false)
        .await
        .expect("create");
    let folder = root.path().join("data").join("playlists").join("Gone");
    let folder = if folder.exists() {
        folder
    } else {
        root.path().join("playlists").join("Gone")
    };
    assert!(folder.exists(), "{}", folder.display());

    mgr.delete_smart_playlist(id).await.expect("delete");
    assert_eq!(mgr.smart_playlist(id).await.expect("read"), None);
    assert!(!folder.exists(), "{}", folder.display());
    mgr.delete_smart_playlist(id).await.expect("idempotent");
}

/// A save of a playlist that is gone is not found.
#[tokio::test]
async fn a_save_of_a_missing_playlist_is_not_found() {
    let db = test_db().await;
    let (mgr, _root) = manager(&db).await;
    let error = mgr
        .save_smart_playlist(&SmartPlaylistSave {
            id: Uuid::new_v4(),
            ..SmartPlaylistSave::default()
        })
        .await
        .expect_err("missing");
    assert!(
        matches!(error, ferrofin_traits::error::ServiceError::NotFound(_)),
        "{error:?}"
    );
}

/// The plans: the tether seeks the provider index by provider and checks
/// each row's item by its primary key; the records read each id, its owner
/// row and its provider id by primary key; the untether deletes by the
/// provider table's primary key. None scans a table.
#[tokio::test]
async fn the_smart_playlist_queries_seek_their_indexes() {
    let db = test_db().await;
    if !ferrofin_db::test_support::is_sqlite(&db) {
        return;
    }
    let tethered = crate::latest_tv_repository::explain_sql(
        &db,
        TETHERED_SQL,
        &[SMART_LISTS_PROVIDER, "x", "t"],
    )
    .await;
    assert!(!tethered.contains("SCAN"), "{tethered}");
    assert!(tethered.contains("(ProviderId=?)"), "{tethered}");
    assert!(
        tethered.contains("sqlite_autoindex_BaseItems_1 (Id=?)"),
        "{tethered}"
    );

    let records =
        crate::latest_tv_repository::explain_sql(&db, RECORDS_SQL, &["[]", "p", "t"]).await;
    assert!(!records.contains("SCAN bi"), "{records}");
    assert!(!records.contains("SCAN p"), "{records}");
    assert!(!records.contains("SCAN bp"), "{records}");
    assert!(
        records.contains("sqlite_autoindex_BaseItems_1 (Id=?)"),
        "{records}"
    );

    let remove =
        crate::latest_tv_repository::explain_sql(&db, REMOVE_PROVIDER_SQL, &["i", "p"]).await;
    assert!(!remove.contains("SCAN"), "{remove}");
    assert!(remove.contains("(ItemId=?"), "{remove}");

    let containers = crate::latest_tv_repository::explain_sql(
        &db,
        TETHERED_CONTAINERS_SQL,
        &[SMART_LISTS_PROVIDER, "p", "b"],
    )
    .await;
    assert!(!containers.contains("SCAN"), "{containers}");
    assert!(containers.contains("(ProviderId=?)"), "{containers}");
}
