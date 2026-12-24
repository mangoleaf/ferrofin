//! The library scan's dynamic-image pass, end to end: a movie library whose
//! NFO declares a genre and whose poster sits beside the file must leave the
//! materialized `Genre` row with a generated 600×600 Primary on disk and in
//! `BaseItemImageInfos` — the file `GET /Genres/{name}/Images/Primary` serves.
//!
//! Port target: `GenreImageProvider` over `BaseDynamicImageProvider`, which
//! Jellyfin runs from `GenresValidator` at the end of library validation.
//!
//! Also the scan side of an item refresh (gl-576): a photo album's refresh and
//! a full-refresh validation run the same providers as custom providers. And
//! a library whose locations changed is a required refresh
//! (`CollectionFolder.RequiresRefresh`, gl-337), which redraws its tile.

use std::path::Path;
use std::sync::Arc;

use ferrofin_core::item_type_lookup::ItemTypeLookup;
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinVirtualFolderManager,
    LibraryScanner, ScanCancel, ScanPasses, ScanRun,
};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_drawing::{ImageCrateEncoder, ImageProcessor};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType};
use ferrofin_traits::library::{ScanTarget, VirtualFolderManager};
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRepository};
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions, ProviderManager};

/// One movie with a Kodi sidecar naming the genre, and a real PNG poster.
fn write_movie_library(media: &Path) {
    let dir = media.join("Heat (1995)");
    std::fs::create_dir_all(&dir).expect("fixture dirs");
    std::fs::write(dir.join("Heat (1995).mkv"), b"").expect("media file");
    std::fs::write(
        dir.join("movie.nfo"),
        r#"<?xml version="1.0"?>
<movie><title>Heat</title><year>1995</year><genre>Crime</genre></movie>"#,
    )
    .expect("nfo");
    let mut poster = image::RgbImage::new(40, 60);
    for px in poster.pixels_mut() {
        *px = image::Rgb([180, 30, 30]);
    }
    poster.save(dir.join("poster.png")).expect("poster");
}

#[tokio::test(flavor = "multi_thread")]
async fn scan_generates_the_genre_collage_from_the_library_posters() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let media = tmp.path().join("movies");
    write_movie_library(&media);
    let meta_root = tmp.path().join("metadata").join("library");

    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrate");
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let vf: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(tmp.path().join("views"))
            .with_item_store(persistence.clone()),
    );
    vf.add_virtual_folder(
        "Movies",
        Some(CollectionTypeOptions::movies),
        &LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            ..LibraryOptions::default()
        },
    )
    .await
    .expect("add library");
    let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ItemTypeLookup::new()),
    ));
    let processor: Arc<dyn ferrofin_traits::drawing::ImageProcessor> = Arc::new(
        ImageProcessor::new(Arc::new(ImageCrateEncoder::new()), tmp.path().join("cache")),
    );
    let scanner = LibraryScanner::new(
        vf,
        Arc::new(ferrofin_core::file_system::FerrofinFileSystem::new()),
        persistence,
    )
    .with_items(Arc::clone(&items))
    .with_image_processor(processor)
    .with_metadata_dir(meta_root.clone());

    scanner.scan_all().await.expect("scan");

    let genre = items
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Genre],
            name: Some("Crime".to_owned()),
            ..InternalItemsQuery::default()
        })
        .await
        .expect("genre query")
        .into_iter()
        .next()
        .expect("the NFO genre is materialized as a Genre row");
    let genre_id = uuid::Uuid::parse_str(&genre.id).expect("genre id");
    let images = items.get_image_infos(genre_id).await.expect("images");
    let primary = images
        .iter()
        .find(|i| i.image_type == ImageType::Primary)
        .expect("the scan generated a Primary for the genre");
    assert_eq!(
        Path::new(&primary.path),
        jellyfin_art_dir(tmp.path(), genre_id).join("poster.png"),
        "written into the genre's own art folder"
    );
    let decoded = image::open(&primary.path).expect("a decodable PNG");
    assert_eq!((decoded.width(), decoded.height()), (600, 600));
    assert_eq!((primary.width, primary.height), (600, 600));
    // The poster's colour lands in the top-left tile — proof the collage was
    // composed from the library's artwork rather than an empty canvas.
    assert_eq!(decoded.to_rgb8().get_pixel(10, 10).0, [180, 30, 30]);

    // A second scan finds the image current and leaves it untouched.
    let before = std::fs::metadata(&primary.path)
        .and_then(|m| m.modified())
        .expect("mtime");
    scanner.scan_all().await.expect("rescan");
    let after = std::fs::metadata(&primary.path)
        .and_then(|m| m.modified())
        .expect("mtime");
    assert_eq!(before, after, "a current collage is not redrawn on rescan");
    let images = items.get_image_infos(genre_id).await.expect("images");
    assert_eq!(
        images
            .iter()
            .filter(|i| i.image_type == ImageType::Primary)
            .count(),
        1
    );
}

/// The provider manager as the server wires it for `POST /Items/{id}/Images`:
/// the item store, the art root and the media-adjacent `ImageFileSaver`.
async fn uploader(
    root: &Path,
    items: &Arc<dyn ItemRepository>,
    vf: &Arc<dyn VirtualFolderManager>,
    persistence: &Arc<FerrofinItemPersistenceService>,
    meta_root: &Path,
) -> ferrofin_providers::LocalProviderManager {
    let paths = Arc::new(ferrofin_core::FerrofinServerApplicationPaths::new(
        root,
        root.join("log"),
        root.join("config"),
        root.join("cache"),
        root.join("web"),
    ));
    let configuration = Arc::new(
        ferrofin_core::FerrofinServerConfigurationManager::load(paths)
            .await
            .expect("configuration"),
    );
    let saver = Arc::new(ferrofin_providers::image_save::ImageFileSaver::new(
        Arc::clone(items),
        Arc::clone(vf),
        configuration,
        meta_root.to_owned().into(),
    ));
    ferrofin_providers::LocalProviderManager::new(Vec::new())
        .with_image_saver(saver)
        .with_image_store(persistence.clone(), meta_root.to_owned())
        .with_remote_images(
            Arc::new(ferrofin_providers::TmdbClient::new()),
            Arc::clone(items),
        )
}

/// A solid `colour` 40×60 PNG, as an upload's body.
fn png(colour: [u8; 3]) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(40, 60, image::Rgb(colour))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("png");
    bytes.into_inner()
}

/// gl-590: a Primary uploaded to a genre is saved beside the genre's own
/// path, as `ImageSaver.SaveImage` saves it (`Genre.IsSaveLocalMetadataEnabled`
/// is true), with the file's own modification time — so neither a rescan nor
/// a full-refresh validation draws the collage over it. A row adopted from
/// Jellyfin stores that path as `%MetadataPath%/Genre/…`, which the item read
/// expands (gl-848); every save stores it that way, a Ferrofin row's too
/// (`ReverseVirtualPath`, gl-1581).
#[rstest::rstest]
#[case::ferrofin(false)]
#[case::adopted(true)]
#[tokio::test(flavor = "multi_thread")]
async fn an_uploaded_genre_primary_survives_rescans(#[case] adopted: bool) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let media = tmp.path().join("movies");
    write_movie_library(&media);
    let metadata = tmp.path().join("metadata");
    let meta_root = metadata.join("library");
    // The server's directories, as the composition root wires them: the
    // internal metadata directory is `{root}/metadata`.
    let virtual_paths = ferrofin_core::virtual_paths::VirtualPathExpander::from_paths(Arc::new(
        ferrofin_core::FerrofinServerApplicationPaths::new(
            tmp.path(),
            tmp.path().join("log"),
            tmp.path().join("config"),
            tmp.path().join("cache"),
            tmp.path().join("web"),
        ),
    ));

    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrate");
    let persistence = Arc::new(
        FerrofinItemPersistenceService::new(db.clone()).with_virtual_paths(virtual_paths.clone()),
    );
    let vf: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(tmp.path().join("views"))
            .with_item_store(persistence.clone()),
    );
    vf.add_virtual_folder(
        "Movies",
        Some(CollectionTypeOptions::movies),
        &LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            ..LibraryOptions::default()
        },
    )
    .await
    .expect("add library");
    let items: Arc<dyn ItemRepository> = Arc::new(
        FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()))
            .with_virtual_paths(virtual_paths),
    );
    let processor: Arc<dyn ferrofin_traits::drawing::ImageProcessor> = Arc::new(
        ImageProcessor::new(Arc::new(ImageCrateEncoder::new()), tmp.path().join("cache")),
    );
    let by_name = ferrofin_core::by_name_store::ByNameStore::new(
        persistence.clone(),
        metadata.join("Genre"),
        metadata.join("MusicGenre"),
        metadata.join("Studio"),
        metadata.join("artists"),
    );
    let scanner = LibraryScanner::new(
        Arc::clone(&vf),
        Arc::new(ferrofin_core::file_system::FerrofinFileSystem::new()),
        persistence.clone(),
    )
    .with_items(Arc::clone(&items))
    .with_image_processor(processor)
    .with_by_name_store(by_name)
    .with_metadata_dir(meta_root.clone());
    scanner.scan_all().await.expect("scan");
    let providers = uploader(tmp.path(), &items, &vf, &persistence, &meta_root).await;

    let genre = items
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Genre],
            name: Some("Crime".to_owned()),
            ..InternalItemsQuery::default()
        })
        .await
        .expect("genre query")
        .into_iter()
        .next()
        .expect("the NFO genre is materialized as a Genre row");
    let genre_id = uuid::Uuid::parse_str(&genre.id).expect("genre id");
    let genre_dir = Path::new(genre.path.as_deref().expect("a by-name path")).to_owned();
    if adopted {
        let mut row = genre.clone();
        row.path = Some("%MetadataPath%/Genre/Crime".to_owned());
        persistence
            .save_items(std::slice::from_ref(&row))
            .await
            .expect("adopted path");
    }
    providers
        .save_image(genre_id, &png(BLUE), "image/png", ImageType::Primary, None)
        .await
        .expect("upload");

    let primary = || async {
        items
            .get_image_infos(genre_id)
            .await
            .expect("images")
            .into_iter()
            .find(|i| i.image_type == ImageType::Primary)
            .expect("a Primary")
    };
    let saved = primary().await;

    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    scanner.scan_all().await.expect("rescan");
    scanner.scan_with(None, &full).await.expect("full rescan");
    assert_eq!(primary().await.path, saved.path);
    let kept = image::open(&saved.path).expect("decodable").to_rgb8();
    assert_eq!(
        (kept.width(), kept.height(), kept.get_pixel(10, 10).0),
        (40, 60, BLUE),
        "the collage was drawn over the upload"
    );
    assert_eq!(
        Path::new(&saved.path),
        genre_dir.join("folder.png"),
        "saved beside the genre, outside its internal metadata folder"
    );
    let stored: Option<String> =
        sql::query_scalar(r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(genre_id))
            .fetch_one(db.pool())
            .await
            .expect("stored path");
    assert_eq!(
        stored.as_deref(),
        Some("%MetadataPath%/Genre/Crime"),
        "every save stores the path tokenised"
    );
}

const RED: [u8; 3] = [180, 30, 30];
const BLUE: [u8; 3] = [30, 30, 180];

/// `colour` under the black rectangle at alpha `0x78` a library tile (a thumb
/// collage) draws over its backdrop, as `StripCollageBuilder` does.
fn dimmed(colour: [u8; 3]) -> [u8; 3] {
    colour.map(|c| u8::try_from((u16::from(c) * (255 - 0x78) + 127) / 255).unwrap_or(u8::MAX))
}

/// A solid `colour` photo at `{dir}/a.png`.
fn write_photo(dir: &Path, colour: [u8; 3]) {
    image::RgbImage::from_pixel(40, 60, image::Rgb(colour))
        .save(dir.join("a.png"))
        .expect("photo");
}

/// A home-video library over `Trip/a.png`, scanned once.
struct PhotoLibrary {
    tmp: tempfile::TempDir,
    album_dir: std::path::PathBuf,
    scanner: LibraryScanner,
    items: Arc<dyn ItemRepository>,
    persistence: Arc<FerrofinItemPersistenceService>,
    vf: Arc<dyn VirtualFolderManager>,
}

impl PhotoLibrary {
    async fn scanned(colour: [u8; 3]) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let media = tmp.path().join("photos");
        let album_dir = media.join("Trip");
        std::fs::create_dir_all(&album_dir).expect("album dir");
        write_photo(&album_dir, colour);
        let db = Database::connect_in_memory().await.expect("connect");
        db.run_migrations().await.expect("migrate");
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        // Wired as the composition root wires it: the item reader is what
        // the manager compares a library's recorded locations through.
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("root").join("default"))
                .with_item_store(persistence.clone())
                .with_items(Arc::clone(&items)),
        );
        vf.add_virtual_folder(
            "Photos",
            Some(CollectionTypeOptions::homevideos),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: media.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("add library");
        let processor: Arc<dyn ferrofin_traits::drawing::ImageProcessor> = Arc::new(
            ImageProcessor::new(Arc::new(ImageCrateEncoder::new()), tmp.path().join("cache")),
        );
        let scanner = LibraryScanner::new(
            Arc::clone(&vf),
            Arc::new(ferrofin_core::file_system::FerrofinFileSystem::new()),
            persistence.clone(),
        )
        .with_items(Arc::clone(&items))
        .with_image_processor(processor)
        .with_metadata_dir(tmp.path().join("metadata").join("library"));
        scanner.scan_all().await.expect("scan");
        Self {
            tmp,
            album_dir,
            scanner,
            items,
            persistence,
            vf,
        }
    }

    async fn uploader(&self) -> ferrofin_providers::LocalProviderManager {
        let root = self.tmp.path();
        uploader(
            root,
            &self.items,
            &self.vf,
            &self.persistence,
            &root.join("metadata").join("library"),
        )
        .await
    }

    async fn row(&self, kind: BaseItemKind, name: &str) -> BaseItemEntity {
        self.items
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![kind],
                name: Some(name.to_owned()),
                ..InternalItemsQuery::default()
            })
            .await
            .expect("query")
            .into_iter()
            .next()
            .expect("row")
    }

    /// The colour of the row's Primary at a pixel of its first tile.
    async fn primary_colour(&self, kind: BaseItemKind, name: &str) -> [u8; 3] {
        let id = uuid::Uuid::parse_str(&self.row(kind, name).await.id).expect("id");
        let images = self.items.get_image_infos(id).await.expect("images");
        let primary = images
            .iter()
            .find(|i| i.image_type == ImageType::Primary)
            .expect("a Primary");
        image::open(&primary.path)
            .expect("decodable")
            .to_rgb8()
            .get_pixel(10, 10)
            .0
    }
}

/// gl-576: a photo album's own refresh (a scan of its folder with the
/// folder-refresh closing passes, as `POST /Items/{id}/Refresh` queues it)
/// runs `PhotoAlbumImageProvider`: forced by a full refresh, behind its date
/// gate on a Default one, not at all with metadata mode `None` or for a
/// locked album.
#[rstest::rstest]
#[case::full_refresh(MetadataRefreshMode::FullRefresh, false, BLUE)]
#[case::default(MetadataRefreshMode::Default, false, RED)]
#[case::mode_none(MetadataRefreshMode::None, false, RED)]
#[case::locked(MetadataRefreshMode::FullRefresh, true, RED)]
#[tokio::test(flavor = "multi_thread")]
async fn a_photo_album_refresh_redraws_its_image_as_its_options_say(
    #[case] mode: MetadataRefreshMode,
    #[case] locked: bool,
    #[case] want: [u8; 3],
) {
    let lib = PhotoLibrary::scanned(RED).await;
    assert_eq!(
        lib.primary_colour(BaseItemKind::PhotoAlbum, "Trip").await,
        RED
    );
    if locked {
        let mut album = lib.row(BaseItemKind::PhotoAlbum, "Trip").await;
        album.is_locked = true;
        lib.persistence
            .save_items(std::slice::from_ref(&album))
            .await
            .expect("lock");
    }
    write_photo(&lib.album_dir, BLUE);

    let options = MetadataRefreshOptions {
        metadata_refresh_mode: mode,
        image_refresh_mode: mode,
        ..MetadataRefreshOptions::default()
    };
    // A folder refresh refreshes nothing above the folder.
    let above = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::None,
        image_refresh_mode: MetadataRefreshMode::None,
        ..MetadataRefreshOptions::default()
    };
    let cancel = ScanCancel::new();
    lib.scanner
        .scan_target(
            &ScanTarget::Paths(vec![lib.album_dir.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &above, &cancel).with_passes(ScanPasses::Touched),
        )
        .await
        .expect("refresh");
    assert_eq!(
        lib.primary_colour(BaseItemKind::PhotoAlbum, "Trip").await,
        want
    );
}

/// Leaves the file at `path` read-only until dropped.
struct ReadOnly(std::path::PathBuf);

impl ReadOnly {
    /// `None`, with the file as it was, where a read-only file can still be
    /// written (running as root).
    fn new(path: std::path::PathBuf) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).expect("chmod");
        let guard = Self(path);
        if std::fs::OpenOptions::new()
            .write(true)
            .open(&guard.0)
            .is_ok()
        {
            eprintln!("skipped: a read-only file is writable here (running as root?)");
            return None;
        }
        Some(guard)
    }
}

/// The path of the row's Primary file.
async fn primary_path(lib: &PhotoLibrary, id: uuid::Uuid) -> std::path::PathBuf {
    lib.items
        .get_image_infos(id)
        .await
        .expect("images")
        .into_iter()
        .find(|i| i.image_type == ImageType::Primary)
        .expect("a Primary")
        .path
        .into()
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
    }
}

/// gl-593: the generated Primary is the last of a photo album's providers, so
/// its refresh's stamp waits for the draw (`RunCustomProvider` counts a
/// failed draw, and `RefreshMetadata` then stamps nothing), and a drawn image
/// saves the row even where the walk saved nothing (`SaveInternal`'s
/// `updateType > None`): its `DateLastSaved`, and so its Etag, moves.
#[tokio::test(flavor = "multi_thread")]
async fn a_photo_album_refresh_stamp_waits_for_its_draw() {
    let lib = PhotoLibrary::scanned(RED).await;
    let album = lib.row(BaseItemKind::PhotoAlbum, "Trip").await;
    let album_id = uuid::Uuid::parse_str(&album.id).expect("id");
    let first = album
        .date_last_refreshed
        .expect("the first scan stamped it");
    let path = ScanTarget::Paths(vec![lib.album_dir.to_string_lossy().into_owned()]);
    let above = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::None,
        image_refresh_mode: MetadataRefreshMode::None,
        ..MetadataRefreshOptions::default()
    };
    let refresh = |mode| {
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: mode,
            image_refresh_mode: mode,
            ..MetadataRefreshOptions::default()
        };
        let lib = &lib;
        let path = &path;
        let above = &above;
        async move {
            let cancel = ScanCancel::new();
            lib.scanner
                .scan_target(
                    path,
                    ScanRun::new(&options, above, &cancel).with_passes(ScanPasses::Touched),
                )
                .await
                .expect("refresh");
        }
    };

    // A full refresh whose draw cannot replace the album's image file.
    let primary = primary_path(&lib, album_id).await;
    {
        let Some(_guard) = ReadOnly::new(primary.clone()) else {
            return;
        };
        refresh(MetadataRefreshMode::FullRefresh).await;
    }
    let failed = lib.row(BaseItemKind::PhotoAlbum, "Trip").await;
    assert_eq!(
        failed.date_last_refreshed,
        Some(first),
        "a failed draw withholds the stamp"
    );

    // The same refresh, drawn.
    refresh(MetadataRefreshMode::FullRefresh).await;
    let drawn = lib.row(BaseItemKind::PhotoAlbum, "Trip").await;
    assert!(drawn.date_last_refreshed.expect("stamped") > first);

    // A default refresh that changes nothing but the image it draws: the
    // album lost its Primary, file and all, so the gate opens.
    lib.persistence
        .save_item_images(album_id, &[])
        .await
        .expect("drop the primary");
    std::fs::remove_file(&primary).expect("remove the file");
    refresh(MetadataRefreshMode::Default).await;
    let redrawn = lib.row(BaseItemKind::PhotoAlbum, "Trip").await;
    assert_eq!(
        lib.primary_colour(BaseItemKind::PhotoAlbum, "Trip").await,
        RED
    );
    assert!(
        redrawn.date_last_saved > drawn.date_last_saved,
        "the drawn image saved the row"
    );
    assert!(
        redrawn.date_last_refreshed > drawn.date_last_refreshed,
        "with the stamp the refresh earned"
    );
}

/// gl-593: library validation draws the photo albums its walk refreshed in
/// its closing passes too, so a full-refresh validation whose album draw
/// fails leaves the album as last refreshed, and the next one stamps it.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_validation_withholds_the_stamp_of_a_failed_album_draw() {
    let lib = PhotoLibrary::scanned(RED).await;
    let album = lib.row(BaseItemKind::PhotoAlbum, "Trip").await;
    let album_id = uuid::Uuid::parse_str(&album.id).expect("id");
    let first = album.date_last_refreshed.expect("stamped");
    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    {
        let Some(_guard) = ReadOnly::new(primary_path(&lib, album_id).await) else {
            return;
        };
        lib.scanner.scan_with(None, &full).await.expect("scan");
    }
    assert_eq!(
        lib.row(BaseItemKind::PhotoAlbum, "Trip")
            .await
            .date_last_refreshed,
        Some(first),
        "a failed draw withholds the stamp"
    );
    lib.scanner.scan_with(None, &full).await.expect("scan");
    assert!(
        lib.row(BaseItemKind::PhotoAlbum, "Trip")
            .await
            .date_last_refreshed
            .expect("stamped")
            > first
    );
}

/// gl-590: a Primary uploaded to a photo album whose library does not save
/// local metadata stays in the album's internal folder, as upstream's does,
/// and a default rescan finds it current and leaves it alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_uploaded_photo_album_primary_survives_a_default_rescan() {
    let lib = PhotoLibrary::scanned(RED).await;
    let album = lib.row(BaseItemKind::PhotoAlbum, "Trip").await;
    let album_id = uuid::Uuid::parse_str(&album.id).expect("id");
    lib.uploader()
        .await
        .save_image(album_id, &png(BLUE), "image/png", ImageType::Primary, None)
        .await
        .expect("upload");

    lib.scanner.scan_all().await.expect("rescan");
    assert_eq!(
        lib.primary_colour(BaseItemKind::PhotoAlbum, "Trip").await,
        BLUE
    );
}

const MUSIC_GENRE: &str = "MediaBrowser.Controller.Entities.Audio.MusicGenre";
const PLAYLIST: &str = "MediaBrowser.Controller.Playlists.Playlist";
const PERSON: &str = "MediaBrowser.Controller.Entities.Person";
const STUDIO: &str = "MediaBrowser.Controller.Entities.Studio";
const YEAR: &str = "MediaBrowser.Controller.Entities.Year";
const MUSIC_ARTIST: &str = "MediaBrowser.Controller.Entities.Audio.MusicArtist";
const BOX_SET: &str = "MediaBrowser.Controller.Entities.Movies.BoxSet";
const COLLECTION_FOLDER: &str = "MediaBrowser.Controller.Entities.CollectionFolder";

/// gl-590, gl-598: an upload is saved beside the item's own path whatever the
/// library says for the kinds whose `IsSaveLocalMetadataEnabled` is
/// overridden to true — a music genre and a playlist (`MusicGenre.cs:63`,
/// `Playlist.cs:126`), a person, a studio, a year and a by-name artist (each
/// also `ContainingFolderPath => Path`), a box set and a library
/// (`CollectionFolder.cs:196`) — while that path is in the server's own
/// directories: data, metadata, and the libraries' root folder. A playlist
/// file or a box-set folder inside a media library whose "Save artwork into
/// media folders" is off keeps its upload in the internal metadata folder:
/// nothing is written into the media.
#[rstest::rstest]
#[case::music_genre(
    MUSIC_GENRE,
    "metadata/MusicGenre/Mix",
    false,
    false,
    Some("folder.png")
)]
#[case::playlist(PLAYLIST, "data/playlists/Mix", true, false, Some("folder.png"))]
#[case::playlist_file_in_a_library(PLAYLIST, "photos/Mix.m3u", true, true, None)]
#[case::person(PERSON, "metadata/People/M/Mix", false, false, Some("folder.png"))]
#[case::studio(STUDIO, "metadata/Studio/Mix", false, false, Some("folder.png"))]
#[case::year(YEAR, "metadata/Year/2020", false, false, Some("folder.png"))]
#[case::by_name_artist(MUSIC_ARTIST, "metadata/artists/Mix", false, false, Some("folder.png"))]
#[case::box_set(
    BOX_SET,
    "data/collections/Mix [boxset]",
    true,
    false,
    Some("folder.png")
)]
#[case::box_set_in_a_library(BOX_SET, "photos/Mix [boxset]", true, false, None)]
#[case::library(COLLECTION_FOLDER, "root/default/Mix", true, false, Some("folder.png"))]
#[tokio::test(flavor = "multi_thread")]
async fn uploads_save_beside_their_path_for_the_overriding_kinds(
    #[case] type_: &str,
    #[case] path: &str,
    #[case] is_folder: bool,
    #[case] is_file: bool,
    #[case] beside: Option<&str>,
) {
    let lib = PhotoLibrary::scanned(RED).await;
    let id = uuid::Uuid::new_v4();
    let path = lib.tmp.path().join(path);
    lib.persistence
        .save_items(&[BaseItemEntity {
            id: guid_to_db(id),
            type_: type_.to_owned(),
            name: Some("Mix".to_owned()),
            path: Some(path.to_string_lossy().into_owned()),
            is_folder,
            is_in_mixed_folder: is_file,
            ..BaseItemEntity::default()
        }])
        .await
        .expect("row");
    lib.uploader()
        .await
        .save_image(id, &png(BLUE), "image/png", ImageType::Primary, None)
        .await
        .expect("upload");
    let images = lib.items.get_image_infos(id).await.expect("images");
    let want = match beside {
        Some(name) => path.join(name),
        None => jellyfin_art_dir(lib.tmp.path(), id).join("poster.png"),
    };
    assert_eq!(
        images
            .iter()
            .find(|i| i.image_type == ImageType::Primary)
            .map(|i| Path::new(&i.path).to_owned()),
        Some(want)
    );
    assert!(
        !lib.tmp.path().join("photos/Mix-poster.png").exists(),
        "nothing written into the media library"
    );
}

/// gl-1741: "Replace all metadata" with "Replace existing images" removes an
/// upload wherever the saver put it, and a backdrop the item lists beside
/// it (`ItemImageProvider.RemoveImages`' `IsSaveLocalMetadataEnabled()`
/// arm); a file there that the item does not list stays. A box set inside a
/// media library is opened to it only by the library's "Save artwork into
/// media folders": without it, the upload in the metadata folder goes and
/// the media folder is left as it is. In a home-video library, whose images
/// are its photos, nothing beside the item goes even with the opt-in.
#[rstest::rstest]
#[case::box_set(BOX_SET, "data/collections/Mix [boxset]", true, None, true, &[])]
#[case::music_genre(MUSIC_GENRE, "metadata/MusicGenre/Mix", false, None, true, &[])]
#[case::box_set_in_a_library(
    BOX_SET,
    "photos/Mix [boxset]",
    true,
    None,
    false,
    &[ImageType::Backdrop]
)]
#[case::box_set_in_an_opted_in_library(
    BOX_SET,
    "opted/Mix [boxset]",
    true,
    Some(CollectionTypeOptions::movies),
    true,
    &[]
)]
#[case::box_set_in_an_opted_in_home_video_library(
    BOX_SET,
    "opted/Mix [boxset]",
    true,
    Some(CollectionTypeOptions::homevideos),
    true,
    &[ImageType::Primary, ImageType::Backdrop]
)]
#[tokio::test(flavor = "multi_thread")]
async fn replacing_all_images_removes_the_art_saved_beside_the_item(
    #[case] type_: &str,
    #[case] path: &str,
    #[case] is_folder: bool,
    #[case] opted_in: Option<CollectionTypeOptions>,
    #[case] saved_beside: bool,
    #[case] kept: &[ImageType],
) {
    let lib = PhotoLibrary::scanned(RED).await;
    if let Some(kind) = opted_in {
        let opted = lib.tmp.path().join("opted");
        std::fs::create_dir_all(&opted).expect("library folder");
        lib.vf
            .add_virtual_folder(
                "Opted",
                Some(kind),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: opted.to_string_lossy().into_owned(),
                    }],
                    save_local_metadata: true,
                    ..LibraryOptions::default()
                },
            )
            .await
            .expect("opted-in library");
    }
    let id = uuid::Uuid::new_v4();
    let path = lib.tmp.path().join(path);
    std::fs::create_dir_all(&path).expect("item folder");
    lib.persistence
        .save_items(&[BaseItemEntity {
            id: guid_to_db(id),
            type_: type_.to_owned(),
            name: Some("Mix".to_owned()),
            path: Some(path.to_string_lossy().into_owned()),
            is_folder,
            // Refreshed before: a Default refresh asks no remote provider.
            date_last_refreshed: Some(chrono::Utc::now()),
            ..BaseItemEntity::default()
        }])
        .await
        .expect("row");
    let manager = lib.uploader().await;
    manager
        .save_image(id, &png(BLUE), "image/png", ImageType::Primary, None)
        .await
        .expect("upload");
    let backdrop = path.join("backdrop.png");
    let unlisted = path.join("notes.png");
    for file in [&backdrop, &unlisted] {
        std::fs::write(file, png(RED)).expect("beside file");
    }
    let mut images = lib.items.get_image_infos(id).await.expect("images");
    let upload = images
        .iter()
        .find(|i| i.image_type == ImageType::Primary)
        .map(|i| std::path::PathBuf::from(&i.path))
        .expect("the upload");
    assert_eq!(
        upload.starts_with(&path),
        saved_beside,
        "{}",
        upload.display()
    );
    images.push(ferrofin_traits::options::ItemImageInfo {
        path: backdrop.to_string_lossy().into_owned(),
        image_type: ImageType::Backdrop,
        date_modified: chrono::Utc::now(),
        width: 0,
        height: 0,
        blur_hash: None,
    });
    lib.persistence
        .save_item_images(id, &images)
        .await
        .expect("backdrop row");

    manager
        .refresh_single_item(
            id,
            &MetadataRefreshOptions {
                remove_old_metadata: true,
                replace_all_images: true,
                ..MetadataRefreshOptions::default()
            },
        )
        .await
        .expect("refresh");

    let left: Vec<ImageType> = lib
        .items
        .get_image_infos(id)
        .await
        .expect("images")
        .iter()
        .map(|i| i.image_type)
        .collect();
    assert_eq!(left, kept);
    assert_eq!(
        upload.exists(),
        kept.contains(&ImageType::Primary),
        "the upload"
    );
    assert_eq!(
        backdrop.exists(),
        kept.contains(&ImageType::Backdrop),
        "the listed backdrop"
    );
    assert!(unlisted.exists(), "a file the item does not list stays");
}

/// A library tile is recorded as any saved image is: its size and blurhash
/// read from the file (`LibraryManager.UpdateImagesAsync`), and the file's own
/// modification time, so `/UserViews` carries `ImageBlurHashes.Primary`.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_tile_is_recorded_with_its_blurhash_and_file_time() {
    let lib = PhotoLibrary::scanned(RED).await;
    let id = uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
        .expect("id");
    let images = lib.items.get_image_infos(id).await.expect("images");
    let tile = images
        .iter()
        .find(|i| i.image_type == ImageType::Primary)
        .expect("a drawn tile");
    let (width, height) = image::image_dimensions(&tile.path).expect("decodable");
    assert_eq!(
        (tile.width, tile.height),
        (
            i32::try_from(width).expect("width"),
            i32::try_from(height).expect("height")
        )
    );
    assert!(
        tile.blur_hash.as_deref().is_some_and(|h| !h.is_empty()),
        "the tile has a blurhash: {tile:?}"
    );
    let modified = std::fs::metadata(&tile.path)
        .and_then(|m| m.modified())
        .map(chrono::DateTime::<chrono::Utc>::from)
        .expect("mtime");
    assert_eq!(
        db_ticks(tile.date_modified),
        db_ticks(modified),
        "the row's date is the file's"
    );
}

/// A date at the database's 100 ns precision.
fn db_ticks(date: chrono::DateTime<chrono::Utc>) -> i64 {
    date.timestamp_nanos_opt().expect("in range") / 100
}

/// gl-576: a library validation whose options run every provider redraws the
/// albums it walked and the library tile past their date gates, where the
/// default validation leaves both current images alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_refresh_validation_redraws_albums_and_the_library_tile() {
    let lib = PhotoLibrary::scanned(RED).await;
    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        dimmed(RED)
    );
    write_photo(&lib.album_dir, BLUE);

    lib.scanner.scan_all().await.expect("default rescan");
    assert_eq!(
        lib.primary_colour(BaseItemKind::PhotoAlbum, "Trip").await,
        RED
    );
    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        dimmed(RED)
    );

    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    lib.scanner
        .scan_with(None, &full)
        .await
        .expect("full rescan");
    assert_eq!(
        lib.primary_colour(BaseItemKind::PhotoAlbum, "Trip").await,
        BLUE
    );
    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        dimmed(BLUE)
    );
}

/// gl-576: a library's own refresh (`ScanTarget::Library` with the
/// folder-refresh closing passes, as `POST /Items/{id}/Refresh` queues it)
/// forces `CollectionFolderImageProvider` when it runs every provider — and
/// leaves a locked library's tile alone, as upstream returns before a locked
/// item's custom providers.
#[rstest::rstest]
#[case::unlocked(false, BLUE)]
#[case::locked(true, RED)]
#[tokio::test(flavor = "multi_thread")]
async fn a_library_refresh_redraws_its_tile_unless_locked(
    #[case] locked: bool,
    #[case] want: [u8; 3],
) {
    let lib = PhotoLibrary::scanned(RED).await;
    let mut library = lib.row(BaseItemKind::CollectionFolder, "Photos").await;
    let library_id = uuid::Uuid::parse_str(&library.id).expect("id");
    if locked {
        library.is_locked = true;
        lib.persistence
            .save_items(std::slice::from_ref(&library))
            .await
            .expect("lock");
    }
    write_photo(&lib.album_dir, BLUE);

    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    let above = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::None,
        image_refresh_mode: MetadataRefreshMode::None,
        ..MetadataRefreshOptions::default()
    };
    let cancel = ScanCancel::new();
    lib.scanner
        .scan_target(
            &ScanTarget::Library(library_id),
            ScanRun::new(&full, &above, &cancel).with_passes(ScanPasses::Touched),
        )
        .await
        .expect("refresh");
    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        dimmed(want)
    );
}

/// gl-594: a library refresh runs every provider on the library's own first
/// refresh (`isFirstRefresh` at `Default` or above), so a Default refresh of
/// a library never refreshed before redraws its tile past the date gate. It
/// stamps the library's `DateLastRefreshed`, so the next Default refresh is
/// behind the gate again.
#[tokio::test(flavor = "multi_thread")]
async fn a_librarys_first_default_refresh_redraws_its_tile() {
    let lib = PhotoLibrary::scanned(RED).await;
    let mut library = lib.row(BaseItemKind::CollectionFolder, "Photos").await;
    let library_id = uuid::Uuid::parse_str(&library.id).expect("id");
    // A library whose tile was drawn before it was ever refreshed (a
    // library row written by an older Ferrofin carries no stamp).
    library.date_last_refreshed = None;
    lib.persistence
        .save_items(std::slice::from_ref(&library))
        .await
        .expect("unstamp");
    let refresh = || async {
        let default = MetadataRefreshOptions::default();
        let above = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::None,
            image_refresh_mode: MetadataRefreshMode::None,
            ..MetadataRefreshOptions::default()
        };
        let cancel = ScanCancel::new();
        lib.scanner
            .scan_target(
                &ScanTarget::Library(library_id),
                ScanRun::new(&default, &above, &cancel).with_passes(ScanPasses::Touched),
            )
            .await
            .expect("refresh");
    };

    write_photo(&lib.album_dir, BLUE);
    refresh().await;
    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        dimmed(BLUE),
        "the first refresh runs every provider"
    );
    assert!(
        lib.row(BaseItemKind::CollectionFolder, "Photos")
            .await
            .date_last_refreshed
            .is_some()
    );

    write_photo(&lib.album_dir, RED);
    refresh().await;
    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        dimmed(BLUE),
        "a refreshed library's current tile is behind its gate"
    );
}

/// gl-337: `CollectionFolder.RequiresRefresh` fires when a library's
/// recorded locations changed, so a Default scan after a media path is added
/// or removed runs every provider of the library (`runAllProviders`) and
/// redraws its tile past the 7-day date gate. A mode `None` scan leaves the
/// flag; the Default refresh clears it (`BeforeMetadataRefresh`): the next
/// scan is behind the gate again.
/// A manager starting over the same unchanged libraries requires nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_whose_locations_changed_redraws_its_tile() {
    let lib = PhotoLibrary::scanned(RED).await;
    let tile = || async {
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await
    };
    let library_id =
        uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
            .expect("id");
    let scan = || async { lib.scanner.scan_all().await.expect("scan") };

    write_photo(&lib.album_dir, BLUE);
    scan().await;
    assert_eq!(
        tile().await,
        dimmed(RED),
        "an unchanged library is behind its gate"
    );

    let extra = lib.tmp.path().join("more photos");
    std::fs::create_dir_all(&extra).expect("extra location");
    let extra = MediaPathInfo {
        path: extra.to_string_lossy().into_owned(),
    };
    lib.vf
        .add_media_path("Photos", &extra)
        .await
        .expect("add a location");
    // `RefreshMetadata` asks no `RequiresRefresh` in a mode `None` pass, and
    // nothing clears the flag there.
    let none = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::None,
        image_refresh_mode: MetadataRefreshMode::None,
        ..MetadataRefreshOptions::default()
    };
    lib.scanner.scan_with(None, &none).await.expect("scan");
    assert_eq!(
        tile().await,
        dimmed(RED),
        "a mode None scan leaves the tile"
    );
    scan().await;
    assert_eq!(
        tile().await,
        dimmed(BLUE),
        "a new location redraws the tile"
    );
    let stamped = lib
        .row(BaseItemKind::CollectionFolder, "Photos")
        .await
        .date_last_refreshed;
    assert!(
        stamped.is_some(),
        "the required refresh is saved and stamped"
    );

    write_photo(&lib.album_dir, RED);
    scan().await;
    assert_eq!(
        tile().await,
        dimmed(BLUE),
        "the refresh took the flag: the next scan is behind the gate"
    );

    lib.vf
        .remove_media_path("Photos", &extra.path)
        .await
        .expect("remove the location");
    scan().await;
    assert_eq!(
        tile().await,
        dimmed(RED),
        "a removed location redraws it too"
    );

    // A restart over the same libraries: the first listing records the
    // locations again and finds them as they were.
    let restarted = FerrofinVirtualFolderManager::new(lib.tmp.path().join("root").join("default"))
        .with_item_store(lib.persistence.clone())
        .with_items(Arc::clone(&lib.items));
    restarted.get_virtual_folders().await.expect("list");
    assert!(
        !restarted.take_library_requires_refresh(library_id),
        "unchanged locations require no refresh"
    );
}

/// The `UserRootFolder` row the library hangs under.
async fn user_root_of(lib: &PhotoLibrary) -> BaseItemEntity {
    lib.items
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::UserRootFolder],
            ..InternalItemsQuery::default()
        })
        .await
        .expect("query")
        .into_iter()
        .next()
        .expect("the root the library hangs under")
}

/// gl-595: the `AggregateFolder`'s refresh (`ScanTarget::All` with the
/// folder-refresh closing passes, told apart from the user root's) runs its
/// own `FolderImageProvider`, forced by a full refresh and stamped; the user
/// root's refresh of every library leaves the aggregate alone.
#[rstest::rstest]
#[case::aggregate(true)]
#[case::user_root(false)]
#[tokio::test(flavor = "multi_thread")]
async fn the_aggregate_folders_refresh_draws_its_own_image(#[case] aggregate: bool) {
    let lib = PhotoLibrary::scanned(RED).await;
    let root = uuid::Uuid::new_v4();
    lib.persistence
        .save_items(&[BaseItemEntity {
            id: guid_to_db(root),
            type_: "MediaBrowser.Controller.Entities.AggregateFolder".to_owned(),
            name: Some("root".to_owned()),
            path: Some(lib.tmp.path().join("root").to_string_lossy().into_owned()),
            is_folder: true,
            ..BaseItemEntity::default()
        }])
        .await
        .expect("aggregate");
    let library = lib.row(BaseItemKind::CollectionFolder, "Photos").await;
    let library_id = uuid::Uuid::parse_str(&library.id).expect("id");
    lib.persistence
        .set_ancestors(library_id, &[root])
        .await
        .expect("ancestors");

    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    let cancel = ScanCancel::new();
    lib.scanner
        .scan_target(
            &ScanTarget::All,
            ScanRun::new(&full, &full, &cancel)
                .with_passes(ScanPasses::Touched)
                .with_aggregate(aggregate),
        )
        .await
        .expect("refresh");
    let row = lib.row(BaseItemKind::AggregateFolder, "root").await;
    let images = lib.items.get_image_infos(root).await.expect("images");
    assert_eq!(
        images.iter().any(|i| i.image_type == ImageType::Primary),
        aggregate,
        "{images:?}"
    );
    assert_eq!(row.date_last_refreshed.is_some(), aggregate);
}

/// gl-950: library validation refreshes the user root at its opening, as
/// upstream's `ValidateTopLibraryFolders` does, before any library is walked:
/// a fresh library's first validation finds no tile to copy and records the
/// refresh; the next validation copies the tile the first one drew.
#[tokio::test(flavor = "multi_thread")]
async fn library_validation_refreshes_the_user_root_before_the_walk() {
    let lib = PhotoLibrary::scanned(RED).await;
    let root = user_root_of(&lib).await;
    let root_id = uuid::Uuid::parse_str(&root.id).expect("id");
    assert!(
        root.date_last_refreshed.is_some(),
        "the first validation records the root's refresh"
    );
    assert!(
        lib.items
            .get_image_infos(root_id)
            .await
            .expect("images")
            .is_empty(),
        "no library tile existed when the root was refreshed"
    );

    lib.scanner.scan_all().await.expect("scan");
    let copy = primary_of(&lib.items, root_id).await;
    assert_eq!(
        image::open(&copy.path)
            .expect("decodable")
            .to_rgb8()
            .get_pixel(10, 10)
            .0,
        dimmed(RED),
        "the next validation copies the library's tile"
    );
}

/// gl-950: every library validation refreshes the user root, as upstream's
/// `ValidateTopLibraryFolders` does (`GetUserRootFolder().RefreshMetadata()`,
/// Default options). A root never refreshed runs every provider, so its
/// current image is recopied from the library tile past the date gate, and
/// its `DateLastRefreshed` is stamped; the next validation leaves both.
#[tokio::test(flavor = "multi_thread")]
async fn library_validation_refreshes_the_user_root() {
    const GREEN: [u8; 3] = [30, 180, 30];
    let lib = PhotoLibrary::scanned(RED).await;
    let root = uuid::Uuid::parse_str(&user_root_of(&lib).await.id).expect("id");
    let colour = || async {
        image::open(primary_of(&lib.items, root).await.path)
            .expect("decodable")
            .to_rgb8()
            .get_pixel(10, 10)
            .0
    };
    // A root whose current copy was drawn before it was ever refreshed (a
    // root row written by an older Ferrofin carries no stamp).
    let mut row = user_root_of(&lib).await;
    row.date_last_refreshed = None;
    lib.persistence
        .save_items(std::slice::from_ref(&row))
        .await
        .expect("unstamp");
    let dir = jellyfin_art_dir(lib.tmp.path(), root);
    std::fs::create_dir_all(&dir).expect("art dir");
    let copy = dir.join("primary.png");
    let draw_green = || async {
        image::RgbImage::from_pixel(40, 60, image::Rgb(GREEN))
            .save(&copy)
            .expect("copy");
        set_primary_of(
            &lib.items,
            &lib.persistence,
            root,
            &copy.to_string_lossy(),
            // Its file's time: an image touched on disk since is redrawn.
            std::fs::metadata(&copy)
                .and_then(|meta| meta.modified())
                .expect("mtime")
                .into(),
        )
        .await;
    };
    draw_green().await;

    lib.scanner.scan_all().await.expect("scan");
    assert_eq!(
        colour().await,
        dimmed(RED),
        "the root's first refresh runs every provider"
    );
    let stamped = user_root_of(&lib).await.date_last_refreshed;
    assert!(stamped.is_some(), "the root's refresh is recorded");

    draw_green().await;
    lib.scanner.scan_all().await.expect("scan");
    assert_eq!(
        colour().await,
        GREEN,
        "a refreshed root's current image is behind its gate"
    );
    assert_eq!(user_root_of(&lib).await.date_last_refreshed, stamped);
}

/// The row's Primary image row.
async fn primary_of(
    items: &Arc<dyn ItemRepository>,
    id: uuid::Uuid,
) -> ferrofin_traits::options::ItemImageInfo {
    items
        .get_image_infos(id)
        .await
        .expect("images")
        .into_iter()
        .find(|i| i.image_type == ImageType::Primary)
        .expect("a Primary")
}

/// Replaces the row's Primary with one at `path`, dated `date_modified`.
async fn set_primary_of(
    items: &Arc<dyn ItemRepository>,
    persistence: &FerrofinItemPersistenceService,
    id: uuid::Uuid,
    path: &str,
    date_modified: chrono::DateTime<chrono::Utc>,
) {
    let mut images = items.get_image_infos(id).await.expect("images");
    images.retain(|i| i.image_type != ImageType::Primary);
    images.insert(
        0,
        ferrofin_traits::options::ItemImageInfo {
            path: path.to_owned(),
            image_type: ImageType::Primary,
            date_modified,
            width: 0,
            height: 0,
            blur_hash: None,
        },
    );
    persistence
        .save_item_images(id, &images)
        .await
        .expect("save images");
}

/// Jellyfin's art folder for `id` under the test's data root
/// (`GetInternalMetadataPath`): `{metadata}/library/{xx}/{id:N}`.
fn jellyfin_art_dir(root: &Path, id: uuid::Uuid) -> std::path::PathBuf {
    let simple = id.simple().to_string();
    root.join("metadata")
        .join("library")
        .join(&simple[..2])
        .join(&simple)
}

/// A movie library whose NFO declares the genre "Crime", scanned once: the
/// genre's collage is drawn from the poster's colour.
struct GenreLibrary {
    tmp: tempfile::TempDir,
    poster: std::path::PathBuf,
    scanner: LibraryScanner,
    items: Arc<dyn ItemRepository>,
    persistence: Arc<FerrofinItemPersistenceService>,
}

impl GenreLibrary {
    async fn scanned() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let media = tmp.path().join("movies");
        write_movie_library(&media);
        let db = Database::connect_in_memory().await.expect("connect");
        db.run_migrations().await.expect("migrate");
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("views"))
                .with_item_store(persistence.clone()),
        );
        vf.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: media.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("add library");
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        let processor: Arc<dyn ferrofin_traits::drawing::ImageProcessor> = Arc::new(
            ImageProcessor::new(Arc::new(ImageCrateEncoder::new()), tmp.path().join("cache")),
        );
        let scanner = LibraryScanner::new(
            vf,
            Arc::new(ferrofin_core::file_system::FerrofinFileSystem::new()),
            persistence.clone(),
        )
        .with_items(Arc::clone(&items))
        .with_image_processor(processor)
        .with_metadata_dir(tmp.path().join("metadata").join("library"));
        scanner.scan_all().await.expect("scan");
        Self {
            poster: media.join("Heat (1995)").join("poster.png"),
            tmp,
            scanner,
            items,
            persistence,
        }
    }

    async fn genre(&self) -> uuid::Uuid {
        let row = self
            .items
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Genre],
                name: Some("Crime".to_owned()),
                ..InternalItemsQuery::default()
            })
            .await
            .expect("query")
            .into_iter()
            .next()
            .expect("the genre");
        uuid::Uuid::parse_str(&row.id).expect("id")
    }

    async fn primary_colour(&self, id: uuid::Uuid) -> [u8; 3] {
        image::open(primary_of(&self.items, id).await.path)
            .expect("decodable")
            .to_rgb8()
            .get_pixel(10, 10)
            .0
    }
}

/// gl-591: an image Jellyfin drew lives in its own sharded folder
/// (`{metadata}/library/{xx}/{id:N}`, `GetInternalMetadataPath`); on an adopted
/// database it is still the genre's own, so a full refresh redraws it as it
/// would one Ferrofin drew (`FetchAsync`), from the poster's new colour.
#[tokio::test(flavor = "multi_thread")]
async fn a_genre_image_jellyfin_drew_is_redrawn_as_its_own() {
    let lib = GenreLibrary::scanned().await;
    let genre = lib.genre().await;
    let drawn = primary_of(&lib.items, genre).await;
    let dir = jellyfin_art_dir(lib.tmp.path(), genre);
    std::fs::create_dir_all(&dir).expect("jellyfin art dir");
    let adopted = dir.join("primary.png");
    std::fs::copy(&drawn.path, &adopted).expect("copy");
    set_primary_of(
        &lib.items,
        &lib.persistence,
        genre,
        &adopted.to_string_lossy(),
        drawn.date_modified,
    )
    .await;
    image::RgbImage::from_pixel(40, 60, image::Rgb(BLUE))
        .save(&lib.poster)
        .expect("poster");

    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    lib.scanner
        .scan_with(None, &full)
        .await
        .expect("full rescan");

    assert_eq!(lib.primary_colour(genre).await, BLUE);
}

/// gl-591: `ValidateImages` drops an image row whose file is gone (an adopted
/// database moved to a new host without its metadata folder), so the genre
/// has no Primary and the next scan draws one.
#[tokio::test(flavor = "multi_thread")]
async fn a_genre_whose_image_file_is_gone_is_drawn_again() {
    let lib = GenreLibrary::scanned().await;
    let genre = lib.genre().await;
    let gone = jellyfin_art_dir(lib.tmp.path(), genre).join("primary.png");
    set_primary_of(
        &lib.items,
        &lib.persistence,
        genre,
        &gone.to_string_lossy(),
        chrono::Utc::now(),
    )
    .await;

    lib.scanner.scan_all().await.expect("rescan");

    assert_eq!(lib.primary_colour(genre).await, RED);
}

/// gl-591: the library tile is never drawn over a Primary that is not the
/// library's own (`HasChanged` / `FetchAsync`), here a remote one, even when
/// the tile file it would have drawn is missing.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_tile_is_never_drawn_over_a_remote_primary() {
    let lib = PhotoLibrary::scanned(RED).await;
    let library =
        uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
            .expect("id");
    let tile = primary_of(&lib.items, library).await;
    std::fs::remove_file(&tile.path).expect("remove the drawn tile");
    let remote = "https://images.example.test/photos.jpg";
    set_primary_of(
        &lib.items,
        &lib.persistence,
        library,
        remote,
        chrono::Utc::now(),
    )
    .await;

    lib.scanner.scan_all().await.expect("rescan");

    assert_eq!(primary_of(&lib.items, library).await.path, remote);
}

/// gl-591: a library tile Jellyfin drew into its own sharded folder is the
/// library's own: a Default rescan leaves it while it is current, as it would
/// one Ferrofin drew, and a forced one redraws it.
#[rstest::rstest]
#[case::default_keeps_a_current_tile(MetadataRefreshMode::Default, RED)]
#[case::forced_redraws(MetadataRefreshMode::FullRefresh, BLUE)]
#[tokio::test(flavor = "multi_thread")]
async fn a_library_tile_jellyfin_drew_is_its_own(
    #[case] mode: MetadataRefreshMode,
    #[case] want: [u8; 3],
) {
    let lib = PhotoLibrary::scanned(RED).await;
    let library =
        uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
            .expect("id");
    let drawn = primary_of(&lib.items, library).await;
    let dir = jellyfin_art_dir(lib.tmp.path(), library);
    std::fs::create_dir_all(&dir).expect("jellyfin art dir");
    let adopted = dir.join("folder.png");
    std::fs::copy(&drawn.path, &adopted).expect("copy");
    std::fs::remove_file(&drawn.path).expect("remove Ferrofin's copy");
    set_primary_of(
        &lib.items,
        &lib.persistence,
        library,
        &adopted.to_string_lossy(),
        drawn.date_modified,
    )
    .await;
    write_photo(&lib.album_dir, BLUE);

    let options = MetadataRefreshOptions {
        metadata_refresh_mode: mode,
        image_refresh_mode: mode,
        ..MetadataRefreshOptions::default()
    };
    lib.scanner.scan_with(None, &options).await.expect("rescan");

    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        dimmed(want)
    );
}

/// gl-591: a library whose tile file is gone loses the row (`ValidateImages`)
/// and is drawn again.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_whose_tile_file_is_gone_is_drawn_again() {
    let lib = PhotoLibrary::scanned(RED).await;
    let library =
        uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
            .expect("id");
    let gone = jellyfin_art_dir(lib.tmp.path(), library).join("folder.png");
    set_primary_of(
        &lib.items,
        &lib.persistence,
        library,
        &gone.to_string_lossy(),
        chrono::Utc::now(),
    )
    .await;

    lib.scanner.scan_all().await.expect("rescan");

    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        dimmed(RED)
    );
}

/// gl-598: a library's uploaded image is saved in the library's own folder
/// (`CollectionFolder.IsSaveLocalMetadataEnabled`), so it moves with a rename,
/// and the renamed library reads it back from there (`LocalImageProvider` on
/// its `ContainingFolderPath`, then `MergeImages`). It is not the library's
/// own drawing, so even a forced refresh never draws the collage over it.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_upload_survives_a_rename_and_a_forced_refresh() {
    let lib = PhotoLibrary::scanned(RED).await;
    let library =
        uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
            .expect("id");
    lib.uploader()
        .await
        .save_image(library, &png(BLUE), "image/png", ImageType::Primary, None)
        .await
        .expect("upload");
    assert_eq!(
        primary_of(&lib.items, library).await.path,
        lib.tmp
            .path()
            .join("root/default/Photos/folder.png")
            .to_string_lossy()
    );

    lib.vf
        .rename_virtual_folder("Photos", "Pictures")
        .await
        .expect("rename");
    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    lib.scanner.scan_with(None, &full).await.expect("rescan");

    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Pictures")
            .await,
        BLUE
    );
}

/// gl-598: an image already in a library's own folder (`root/default/<name>`,
/// where Jellyfin keeps an adopted library's `folder.jpg`) becomes the
/// library's image on the next pass — unless the library is locked, which runs
/// no image provider and keeps the tile its first scan drew (a thumb collage,
/// so under the collage's shadow).
#[rstest::rstest]
#[case::unlocked(false, BLUE)]
#[case::locked(true, dimmed(RED))]
#[tokio::test(flavor = "multi_thread")]
async fn a_librarys_own_folder_image_is_read_unless_it_is_locked(
    #[case] locked: bool,
    #[case] want: [u8; 3],
) {
    let lib = PhotoLibrary::scanned(RED).await;
    if locked {
        let mut row = lib.row(BaseItemKind::CollectionFolder, "Photos").await;
        row.is_locked = true;
        lib.persistence
            .save_items(std::slice::from_ref(&row))
            .await
            .expect("lock");
    }
    std::fs::write(
        lib.tmp.path().join("root/default/Photos/folder.png"),
        png(BLUE),
    )
    .expect("folder image");

    lib.scanner.scan_all().await.expect("rescan");

    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        want
    );
}

/// gl-788: `CollectionFolderLocalImageProvider` (`Order` 1) reads a library's
/// media locations after its own folder (`LocalImageProvider`, `Order` 0):
/// a `folder.png` at the media root becomes the library's image in place of
/// the collage, and one in the library's own folder wins over it, as
/// `MergeImages` takes the first image found of a type.
#[rstest::rstest]
#[case::media_root(false, BLUE)]
#[case::own_folder_first(true, RED)]
#[tokio::test(flavor = "multi_thread")]
async fn a_librarys_media_root_image_is_read_after_its_own_folder(
    #[case] own_folder: bool,
    #[case] want: [u8; 3],
) {
    let lib = PhotoLibrary::scanned(RED).await;
    std::fs::write(lib.tmp.path().join("photos/folder.png"), png(BLUE)).expect("media image");
    if own_folder {
        std::fs::write(
            lib.tmp.path().join("root/default/Photos/folder.png"),
            png(RED),
        )
        .expect("own image");
    }

    lib.scanner.scan_all().await.expect("rescan");

    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        want
    );
}

/// gl-788: the media locations are read without their subfolders
/// (`GetFiles(path, …, recursive: false)`), so a poster inside a media
/// subfolder never becomes the library's image; the tile stays its collage.
#[tokio::test(flavor = "multi_thread")]
async fn a_media_subfolder_image_is_not_the_librarys() {
    let lib = PhotoLibrary::scanned(RED).await;
    std::fs::write(lib.album_dir.join("poster.png"), png(BLUE)).expect("subfolder image");

    lib.scanner.scan_all().await.expect("rescan");

    let library =
        uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
            .expect("id");
    let primary = primary_of(&lib.items, library).await.path;
    assert!(
        primary.ends_with("poster.png") && !primary.contains("Trip"),
        "the library keeps its collage: {primary}"
    );
}

/// gl-788: the media-location read names the library's own files as
/// upstream's `PopulatePrimaryImages` does, after the library folder
/// (`FileNameWithoutExtension`): a `Photos.png` at the media root of the
/// "Photos" library is its image.
#[tokio::test(flavor = "multi_thread")]
async fn a_media_root_image_named_after_the_library_is_read() {
    let lib = PhotoLibrary::scanned(RED).await;
    std::fs::write(lib.tmp.path().join("photos/Photos.png"), png(BLUE)).expect("named image");

    lib.scanner.scan_all().await.expect("rescan");

    assert_eq!(
        lib.primary_colour(BaseItemKind::CollectionFolder, "Photos")
            .await,
        BLUE
    );
}

/// gl-1828: a link at the media root whose file is gone is no image of the
/// library, though it is named as one: the library keeps the tile its first
/// scan drew, and no later scan takes the tile away and draws it again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_dangling_link_at_the_media_root_leaves_the_library_its_tile() {
    let lib = PhotoLibrary::scanned(RED).await;
    let library =
        uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
            .expect("id");
    let tile = primary_of(&lib.items, library).await;
    let drawn = std::fs::metadata(&tile.path).expect("tile").modified();
    std::os::unix::fs::symlink(
        lib.tmp.path().join("gone.png"),
        lib.tmp.path().join("photos/folder.png"),
    )
    .expect("link");

    lib.scanner.scan_all().await.expect("rescan");

    assert_eq!(primary_of(&lib.items, library).await, tile);
    assert_eq!(
        std::fs::metadata(&tile.path).expect("tile").modified().ok(),
        drawn.ok(),
        "not drawn again"
    );
}

/// gl-1828: a linked `extrafanart` in a library's own folder gives the library
/// its backdrops, as in Jellyfin. The files behind the link are not the
/// server's: an upload in the place of one leaves it, and one saved there
/// takes a name that is free.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_librarys_linked_extrafanart_is_read_and_never_written_over() {
    let lib = PhotoLibrary::scanned(RED).await;
    let root = lib.tmp.path();
    let art = root.join("elsewhere");
    let own = root.join("root/default/Photos");
    std::fs::create_dir(&art).expect("mkdir");
    std::fs::write(art.join("one.png"), png(RED)).expect("art");
    std::os::unix::fs::symlink(&art, own.join("extrafanart")).expect("link");
    std::fs::create_dir_all(root.join("config")).expect("mkdir");
    std::fs::write(
        root.join("config/system.json"),
        r#"{"ImageSavingConvention":"Compatible"}"#,
    )
    .expect("config");
    lib.scanner.scan_all().await.expect("rescan");
    let library =
        uuid::Uuid::parse_str(&lib.row(BaseItemKind::CollectionFolder, "Photos").await.id)
            .expect("id");
    let backdrops = async || -> Vec<std::path::PathBuf> {
        let images = lib.items.get_image_infos(library).await.expect("images");
        images
            .into_iter()
            .filter(|i| i.image_type == ImageType::Backdrop)
            .map(|i| i.path.into())
            .collect()
    };
    assert_eq!(backdrops().await, [own.join("extrafanart/one.png")]);

    let uploader = lib.uploader().await;
    let upload = async |index| {
        uploader
            .save_image(library, &png(BLUE), "image/png", ImageType::Backdrop, index)
            .await
            .expect("upload");
    };
    upload(Some(0)).await;
    assert_eq!(backdrops().await, [own.join("fanart.png")]);
    // `fanart1`, the next upload's name, is taken behind the link.
    std::fs::write(art.join("fanart1.png"), png(RED)).expect("art");
    upload(None).await;
    assert_eq!(
        backdrops().await,
        [own.join("fanart.png"), own.join("extrafanart/fanart2.png")]
    );

    for (file, colour) in [
        ("one.png", RED),
        ("fanart1.png", RED),
        ("fanart2.png", BLUE),
    ] {
        assert_eq!(std::fs::read(art.join(file)).expect(file), png(colour));
    }
}
