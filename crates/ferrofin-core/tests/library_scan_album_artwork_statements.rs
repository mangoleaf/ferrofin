//! A library rescan reads its albums' stored images in one go.
//!
//! After the walk, the closing passes check each album's cover: the
//! album-covers pass did (`finish_album_artwork`), and since gl-1633 the
//! dynamic image pass does (`MusicAlbumImageProvider`). The first read each
//! album's image rows with a statement of its own, on every scan and for
//! unchanged albums too: one read per album, thousands on a music library
//! (gl-1277). Each pass reads them in one batched read per window. (An album
//! with no image and no track cover is still read on its own each scan, as
//! upstream's `HasChanged` asks its children for one; every album here has a
//! cover.)
//!
//! This binary records the statements one call runs ([`sql_statements`]).

mod sql_statements;

use std::path::Path;
use std::sync::Arc;

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::ItemTypeLookup;
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinVirtualFolderManager,
    LibraryScanner,
};
use ferrofin_db::Database;
use ferrofin_db::test_support::{is_sqlite, test_db};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::ItemRepository;
use sql_statements::{record_statements, statements_of};
use uuid::Uuid;

/// A music library of `albums` albums, each with a `cover.jpg` and two
/// tracks, under `root`, and a scanner that stores it in `db`.
async fn music_library(
    db: &Database,
    root: &Path,
    albums: usize,
) -> (LibraryScanner, Arc<dyn ItemRepository>) {
    let media = root.join("music");
    for album in 0..albums {
        let dir = media.join("Artist").join(format!("Album {album}"));
        std::fs::create_dir_all(&dir).unwrap();
        image::RgbImage::from_pixel(4, 4, image::Rgb([40, 80, u8::try_from(album).unwrap()]))
            .save(dir.join("cover.jpg"))
            .unwrap();
        for track in 1..=2 {
            std::fs::write(dir.join(format!("0{track} Track.flac")), b"").unwrap();
        }
    }
    let store = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let vf: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(root.join("views")).with_item_store(store.clone()),
    );
    vf.add_virtual_folder(
        "Music",
        Some(CollectionTypeOptions::music),
        &LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            ..LibraryOptions::default()
        },
    )
    .await
    .unwrap();
    let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ItemTypeLookup::new()),
    ));
    let scanner = LibraryScanner::new(vf, Arc::new(FerrofinFileSystem::new()), store)
        .with_items(items.clone())
        .with_metadata_dir(root.join("metadata"))
        .with_image_processor(Arc::new(ferrofin_drawing::ImageProcessor::new(
            Arc::new(ferrofin_drawing::ImageCrateEncoder::new()),
            root.join("image-cache"),
        )));
    (scanner, items)
}

/// The image paths every album and track stores, by item.
async fn stored_images(items: &dyn ItemRepository) -> Vec<(String, Vec<String>)> {
    let rows = items
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::MusicAlbum, BaseItemKind::Audio],
            recursive: true,
            ..InternalItemsQuery::default()
        })
        .await
        .unwrap();
    let mut stored = Vec::new();
    for row in rows {
        let images = items
            .get_image_infos(Uuid::parse_str(&row.id).unwrap())
            .await
            .unwrap();
        stored.push((row.id, images.into_iter().map(|image| image.path).collect()));
    }
    stored.sort();
    stored
}

/// How many statements read one item's image rows.
fn one_item_image_reads(statements: &[String]) -> usize {
    statements
        .iter()
        .filter(|s| s.contains(r#"FROM "BaseItemImageInfos" WHERE "ItemId" = ?1"#))
        .count()
}

/// How many statements a rescan of a library of `albums` albums runs that
/// read one item's image rows. `None` on PostgreSQL, whose statement text the
/// count does not match.
async fn rescan_one_item_image_reads(albums: usize) -> Option<usize> {
    let root = tempfile::tempdir().unwrap();
    let db = test_db().await;
    let (scanner, items) = music_library(&db, root.path(), albums).await;
    Box::pin(scanner.scan_all()).await.unwrap();
    let before = stored_images(items.as_ref()).await;
    assert_eq!(before.len(), albums * 3, "the albums and their tracks");
    assert_eq!(
        before.iter().filter(|(_, paths)| paths.len() == 1).count(),
        albums,
        "every album stores its cover, and no track, which embeds none: {before:#?}"
    );

    let (rescanned, statements) = statements_of(Box::pin(scanner.scan_all())).await;

    rescanned.unwrap();
    assert_eq!(
        stored_images(items.as_ref()).await,
        before,
        "an unchanged rescan keeps every image"
    );
    is_sqlite(&db).then(|| one_item_image_reads(&statements))
}

// A multi-thread runtime, as the server runs the scan on.
#[tokio::test(flavor = "multi_thread")]
async fn a_rescan_reads_no_album_images_one_album_at_a_time() {
    record_statements();
    // The rescan's own reads of single rows (the root folders it refreshes
    // at its opening) do not grow with the albums. On PostgreSQL there are no
    // counts, and only the rows are checked.
    assert_eq!(
        rescan_one_item_image_reads(3).await,
        rescan_one_item_image_reads(6).await,
        "no album's images are read on their own"
    );
}
