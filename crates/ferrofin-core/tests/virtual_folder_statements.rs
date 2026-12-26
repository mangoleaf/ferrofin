//! The library list (`GET /Library/VirtualFolders`) reads every library's row
//! in one statement and their images in another, however many there are.

mod sql_statements;

use std::sync::Arc;

use chrono::Utc;
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinVirtualFolderManager,
    ItemTypeLookup,
};
use ferrofin_db::test_support::test_db;
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::entities::ImageType;
use ferrofin_traits::library::VirtualFolderManager as _;
use ferrofin_traits::options::ItemImageInfo;
use ferrofin_traits::persistence::ItemPersistenceService as _;
use sql_statements::{record_statements, statements_of};
use uuid::Uuid;

#[tokio::test]
async fn the_library_list_reads_all_libraries_at_once() {
    record_statements();
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("default");
    let db = test_db().await;
    let store = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let items = FerrofinItemRepository::new(db, Arc::new(ItemTypeLookup::new()));
    let folders = FerrofinVirtualFolderManager::new(&root)
        .with_item_store(store.clone())
        .with_items(Arc::new(items));
    for name in ["Shows", "Movies", "Music", "Books", "Photos", "Mixed"] {
        let media = tmp.path().join(name);
        std::fs::create_dir(&media).expect("media folder");
        let options = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            ..LibraryOptions::default()
        };
        folders
            .add_virtual_folder(name, None, &options)
            .await
            .expect("add");
    }

    // As the file system lists the folders, each with its own fields.
    let list = async || folders.get_virtual_folders().await.expect("list");
    let on_disk: Vec<_> = std::fs::read_dir(&root)
        .expect("root")
        .map(|entry| entry.expect("entry").file_name().into_string().ok())
        .collect();
    let (before, statements) = statements_of(list()).await;
    assert_eq!(statements.len(), 2, "{statements:#?}");
    let names: Vec<_> = before.iter().map(|folder| folder.name.clone()).collect();
    assert_eq!(names, on_disk);
    for folder in &before {
        let media = tmp.path().join(folder.name.as_deref().expect("name"));
        assert_eq!(folder.locations, [media.to_string_lossy()]);
        assert_eq!(folder.primary_image_item_id, None);
    }

    // The image of one library shows on that one alone.
    let id = |at: usize| {
        let id: &Option<String> = &before[at].item_id;
        Uuid::parse_str(id.as_deref().expect("ItemId")).expect("uuid")
    };
    let image = ItemImageInfo {
        path: tmp.path().join("poster.png").to_string_lossy().into_owned(),
        image_type: ImageType::Primary,
        date_modified: Utc::now(),
        width: 0,
        height: 0,
        blur_hash: None,
    };
    store
        .save_item_images(id(4), &[image])
        .await
        .expect("image");
    let mut expected = before.clone();
    expected[4].primary_image_item_id = expected[4].item_id.clone();
    assert_eq!(list().await, expected);

    // A library without its row is listed as before and gets the row back.
    store.delete_items(&[id(1)]).await.expect("delete the row");
    assert!(!store.item_exists(id(1)).await.expect("read"));
    assert_eq!(list().await, expected);
    assert!(store.item_exists(id(1)).await.expect("read"));
    let (healed, statements) = statements_of(list()).await;
    assert_eq!(healed, expected);
    assert_eq!(statements.len(), 2, "{statements:#?}");
}
