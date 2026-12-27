//! A library rescan reads nothing more for a playlist it leaves unread, unless
//! the playlist's file names tracks that are not stored (gl-2290): those are
//! looked up in one statement, however many there are.
//!
//! This binary records the statements one call runs ([`sql_statements`]).

mod sql_statements;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::ItemTypeLookup;
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinVirtualFolderManager,
    LibraryScanner,
};
use ferrofin_db::test_support::{is_sqlite, test_db};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_traits::library::VirtualFolderManager;
use sql_statements::{record_statements, statements_of};

/// The statements of a rescan of one track and a playlist file that names it
/// and `missing` files that do not exist, each with how often it runs. `None`
/// on PostgreSQL, whose text the test does not match.
async fn rescan(missing: usize) -> Option<HashMap<String, usize>> {
    let root = tempfile::tempdir().unwrap();
    let media = root.path().join("music");
    std::fs::create_dir_all(media.join("Artist/Album")).unwrap();
    std::fs::write(media.join("Artist/Album/One.flac"), b"").unwrap();
    let mut entries = "One.flac\n".to_owned();
    for entry in 0..missing {
        writeln!(entries, "Gone {entry}.flac").unwrap();
    }
    std::fs::write(media.join("Artist/Album/Mix.m3u"), entries).unwrap();
    let db = test_db().await;
    let store = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let folders: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(root.path().join("views")).with_item_store(store.clone()),
    );
    let options = LibraryOptions {
        path_infos: vec![MediaPathInfo {
            path: media.to_string_lossy().into_owned(),
        }],
        ..LibraryOptions::default()
    };
    folders
        .add_virtual_folder("Music", Some(CollectionTypeOptions::music), &options)
        .await
        .unwrap();
    let items = FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()));
    let scanner = LibraryScanner::new(folders, Arc::new(FerrofinFileSystem::new()), store)
        .with_items(Arc::new(items));
    Box::pin(scanner.scan_all()).await.unwrap();

    let (outcome, statements) = statements_of(Box::pin(scanner.scan_all())).await;
    outcome.unwrap();
    is_sqlite(&db).then(|| {
        let mut counts = HashMap::new();
        for statement in statements {
            *counts.entry(statement).or_default() += 1;
        }
        counts
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_playlist_entries_are_looked_up_in_one_statement() {
    record_statements();
    let (Some(whole), Some(short)) = (rescan(0).await, rescan(40).await) else {
        return;
    };
    let more: Vec<&String> = short
        .iter()
        .filter(|(text, count)| **count > whole.get(*text).copied().unwrap_or(0))
        .map(|(text, _)| text)
        .collect();
    let runs = |counts: &HashMap<String, usize>| counts.values().sum::<usize>();
    // The entries, the members they stand between, and the lookup.
    assert_eq!(runs(&short), runs(&whole) + 3, "{more:#?}");
    let paths = ferrofin_db::numbered_placeholders(1..=40);
    let lookup = format!(r#""Path" IN ({paths})"#);
    assert!(more.iter().any(|text| text.contains(&lookup)), "{more:#?}");
    let reads_entries = |text: &&String| text.contains(r#"FROM "LinkedChildren" l JOIN"#);
    assert_eq!(more.iter().copied().filter(|t| reads_entries(t)).count(), 1);
    assert_eq!(whole.keys().filter(reads_entries).count(), 0, "read whole");
}
