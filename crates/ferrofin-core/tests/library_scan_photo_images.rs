//! A photo's Primary image is the photo file itself, through real scans.
//!
//! `PhotoProvider.FetchAsync` calls `SetImagePath` on every run, which dates
//! the image by the file's last write time and resets its size, and its
//! `ImageUpdate` result makes the save force `UpdateImagesAsync` over the
//! item's images. So every run of the provider measures the photo again: a
//! changed file, or any full refresh. A plain rescan of an unchanged photo
//! does not run the provider (`MetadataService.GetProviders`) and finds the
//! image current (`ImageNeedsRefresh`), so it measures nothing.
//!
//! A file rewritten with its mtime put back is what tells those apart without
//! counting decodes: the row only moves if something measured the file.
//!
//! A photo whose provider does not run (a locked one, or any plain rescan)
//! keeps its stored row, and upstream still compares that row with the file:
//! `Folder.ValidateChildrenInternal` runs `UpdateImagesAsync` over every
//! unchanged current child (a saved one reaches it through
//! `RunMetadataSavers`), which measures each image `ImageNeedsRefresh` finds
//! more than a second from its file's last write time.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone as _, Utc};
use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id};
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinVirtualFolderManager,
    LibraryScanner, ScanCancel, ScanPasses, ScanRun,
};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_drawing::{ImageCrateEncoder, ImageProcessor};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType, MetadataField};
use ferrofin_traits::drawing::ImageProcessor as _;
use ferrofin_traits::library::{ScanTarget, VirtualFolderManager};
use ferrofin_traits::options::ItemImageInfo;
use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRepository};
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
use uuid::Uuid;

mod counting_images;
use counting_images::CountingImages;

/// The red-dominant look of the first version of the photo.
const RED: [u8; 3] = [200, 30, 30];
/// The blue-dominant look of the edited version.
const BLUE: [u8; 3] = [30, 30, 200];

/// When the photo was first written: a whole second, which the database's
/// tenth-of-a-microsecond dates hold exactly.
fn first_write() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2020, 1, 2, 3, 4, 5)
        .single()
        .expect("a date")
}

/// A library of one photo.
struct Library {
    _tmp: tempfile::TempDir,
    items: Arc<dyn ItemRepository>,
    persistence: Arc<FerrofinItemPersistenceService>,
    scanner: LibraryScanner,
    processor: Arc<CountingImages>,
    photo: PathBuf,
}

impl Library {
    /// A library holding a 40×60 red photo, not yet scanned.
    async fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tmp");
        let media = tmp.path().join("photos");
        std::fs::create_dir_all(&media).expect("mkdir");
        let photo = media.join("shot.jpg");
        write_photo(&photo, 40, 60, RED);
        set_last_write_time(&photo, first_write());
        let db = Database::connect_in_memory().await.expect("connect");
        db.run_migrations().await.expect("migrate");
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("views"))
                .with_item_store(persistence.clone()),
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
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        let processor = Arc::new(CountingImages::new(ImageProcessor::new(
            Arc::new(ImageCrateEncoder::new()),
            tmp.path().join("cache"),
        )));
        let scanner = LibraryScanner::new(
            vf,
            Arc::new(FerrofinFileSystem::new()),
            Arc::clone(&persistence) as _,
        )
        .with_items(Arc::clone(&items))
        .with_image_processor(Arc::clone(&processor) as _)
        .with_progress_every(0);
        Self {
            _tmp: tmp,
            items,
            persistence,
            scanner,
            processor,
            photo,
        }
    }

    /// The photo's id.
    fn id(&self) -> Uuid {
        derive_item_id(BaseItemKind::Photo, &self.photo.to_string_lossy()).expect("id")
    }

    /// The photo's stored row.
    async fn row(&self) -> BaseItemEntity {
        self.items
            .retrieve_item(self.id())
            .await
            .expect("read the photo")
            .expect("the photo's row")
    }

    /// Edits the photo's row, as the metadata editor does.
    async fn edit(&self, change: impl FnOnce(&mut BaseItemEntity)) {
        let mut row = self.row().await;
        change(&mut row);
        self.persistence
            .save_items(std::slice::from_ref(&row))
            .await
            .expect("save the edit");
    }

    /// Locks the photo's metadata, as the metadata editor's lock does.
    async fn lock(&self) {
        self.edit(|row| row.is_locked = true).await;
    }

    /// Stores `image` as the photo's only image row.
    async fn store(&self, image: &ItemImageInfo) {
        self.persistence
            .save_item_images(self.id(), std::slice::from_ref(image))
            .await
            .expect("store the image row");
    }

    /// How many measurements (a size or a blurhash) the scans asked for.
    fn measured(&self) -> usize {
        self.processor.measured()
    }

    /// The cache tag clients key the photo's `image` by.
    async fn tag(&self, image: &ItemImageInfo) -> Option<String> {
        self.processor
            .get_image_cache_tag(Some(&self.photo.to_string_lossy()), image)
            .await
            .expect("tag")
    }

    /// The stored Primary image row of the photo.
    async fn primary(&self) -> ItemImageInfo {
        self.items
            .get_image_infos(self.id())
            .await
            .expect("image rows")
            .into_iter()
            .find(|image| image.image_type == ImageType::Primary)
            .expect("the photo's Primary row")
    }

    /// Rewrites the photo with new pixels and a new size, leaving its last
    /// write time where it was: an edit a plain rescan cannot see.
    fn edit_keeping_mtime(&self) {
        write_photo(&self.photo, 90, 30, BLUE);
        set_last_write_time(&self.photo, first_write());
    }

    /// Moves the photo's last write time past the one second
    /// `ImageNeedsRefresh` tolerates, and returns it.
    fn touch(&self) -> DateTime<Utc> {
        let moved = first_write() + Duration::hours(1);
        set_last_write_time(&self.photo, moved);
        moved
    }
}

/// Writes a `width`×`height` JPEG of `base`, with enough of a pattern that
/// its blurhash follows the pixels.
fn write_photo(path: &Path, width: u32, height: u32, base: [u8; 3]) {
    let mut photo = image::RgbImage::new(width, height);
    for (x, y, pixel) in photo.enumerate_pixels_mut() {
        let [r, g, b] = base;
        *pixel = image::Rgb([
            r.saturating_add(u8::try_from(x % 40).expect("under 40")),
            g.saturating_add(u8::try_from(y % 40).expect("under 40")),
            b,
        ]);
    }
    photo.save(path).expect("write the photo");
}

fn set_last_write_time(path: &Path, at: DateTime<Utc>) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open")
        .set_modified(at.into())
        .expect("set mtime");
}

/// The refresh jellyfin-web's "Replace all metadata" sends: every provider
/// runs, whatever looks stale.
fn full_refresh() -> MetadataRefreshOptions {
    MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        replace_all_metadata: true,
        ..MetadataRefreshOptions::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_photos_image_is_dated_by_its_file() {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");

    let image = library.primary().await;
    assert_eq!(image.date_modified, first_write());
    assert_eq!((image.width, image.height), (40, 60));
    assert!(image.blur_hash.is_some(), "the first scan hashes the photo");
}

/// The reported bug: the rescan counted the photo as updated, and its image
/// row kept the first scan's size, blurhash and a 1970 date.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_photo_is_measured_again() {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");
    let first = library.primary().await;

    write_photo(&library.photo, 90, 30, BLUE);
    let moved = library.touch();
    library.scanner.scan_all().await.expect("rescan");

    let image = library.primary().await;
    assert_eq!((image.width, image.height), (90, 30));
    assert_eq!(image.date_modified, moved);
    assert_ne!(image.blur_hash, first.blur_hash);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_touched_photo_takes_its_files_new_date() {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");
    let first = library.primary().await;

    let moved = library.touch();
    library.scanner.scan_all().await.expect("rescan");

    let image = library.primary().await;
    assert_eq!(image.date_modified, moved);
    assert_eq!((image.width, image.height), (first.width, first.height));
    assert_eq!(image.blur_hash, first.blur_hash);
}

/// An unchanged photo on a plain rescan costs no decode, here or upstream.
/// The edit keeps the mtime, so a measurement would show in the row.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_rescan_does_not_measure_a_photo_whose_mtime_did_not_move() {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");
    let first = library.primary().await;

    library.edit_keeping_mtime();
    library.scanner.scan_all().await.expect("rescan");

    let image = library.primary().await;
    assert_eq!((image.width, image.height), (first.width, first.height));
    assert_eq!(image.blur_hash, first.blur_hash);
    assert_eq!(image.date_modified, first.date_modified);
}

/// The way out of the case above: a full refresh runs `PhotoProvider` over
/// any photo, so it measures the file whatever its date says.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_refresh_measures_a_photo_whose_mtime_did_not_move() {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");
    let first = library.primary().await;

    library.edit_keeping_mtime();
    library
        .scanner
        .scan_with(None, &full_refresh())
        .await
        .expect("full refresh");

    let image = library.primary().await;
    assert_eq!((image.width, image.height), (90, 30));
    assert_ne!(image.blur_hash, first.blur_hash);
    assert_eq!(image.date_modified, first.date_modified);
}

/// gl-1126: a locked photo's provider does not run, so its row is the one
/// stored, and the file it was measured from has changed since. Upstream's
/// `UpdateImagesAsync` over the current child finds the row more than a
/// second from the file (`ImageNeedsRefresh`) and measures it, so its size,
/// blurhash and date (and the tag that hashes the date) follow the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_locked_photo_is_measured_again_when_its_file_changes() {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");
    let first = library.primary().await;
    library.lock().await;

    write_photo(&library.photo, 90, 30, BLUE);
    let moved = library.touch();
    library.scanner.scan_all().await.expect("rescan");

    let image = library.primary().await;
    assert_eq!((image.width, image.height), (90, 30));
    assert_eq!(image.date_modified, moved);
    assert_ne!(image.blur_hash, first.blur_hash);
    assert_ne!(library.tag(&image).await, library.tag(&first).await);
}

/// gl-1126: a row stored before gl-1057 dates the photo 1970. A plain rescan
/// does not run the photo's provider, so only the comparison with the file
/// can put it right; it measures the photo once and stores the file's date.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_rescan_measures_a_photo_row_dated_before_its_file() {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");
    let first = library.primary().await;
    library
        .store(&ItemImageInfo {
            date_modified: DateTime::<Utc>::UNIX_EPOCH,
            ..first.clone()
        })
        .await;

    library.edit_keeping_mtime();
    library.scanner.scan_all().await.expect("rescan");

    let image = library.primary().await;
    assert_eq!((image.width, image.height), (90, 30));
    assert_ne!(image.blur_hash, first.blur_hash);
    assert_eq!(image.date_modified, first_write());
}

/// Once the rows agree with their files, a plain rescan measures nothing.
/// The photo's row is first dated 1970 and settled by a rescan, then the
/// photo is locked and edited and settled by another.
#[tokio::test(flavor = "multi_thread")]
async fn a_rescan_of_settled_photos_measures_nothing() {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");
    let first = library.primary().await;
    library
        .store(&ItemImageInfo {
            date_modified: DateTime::<Utc>::UNIX_EPOCH,
            ..first
        })
        .await;
    library
        .scanner
        .scan_all()
        .await
        .expect("the rescan that settles the 1970 row");
    library.lock().await;
    write_photo(&library.photo, 90, 30, BLUE);
    library.touch();
    library
        .scanner
        .scan_all()
        .await
        .expect("the rescan that settles the locked edit");
    let settled = library.primary().await;
    assert_eq!((settled.width, settled.height), (90, 30));

    let before = library.measured();
    library.scanner.scan_all().await.expect("rescan");
    library.scanner.scan_all().await.expect("rescan");

    assert_eq!(
        library.measured(),
        before,
        "a settled photo is not measured"
    );
    assert_eq!(library.primary().await, settled);
}

/// gl-1530: `PhotoProvider.HasChanged` runs the photo's reader whenever the
/// file's mtime drifted from the stored `DateModified`, below `Default` too
/// (`GetProviders` runs the monitors that fired), and against an unset
/// `DateModified` (`DateTime.MinValue`), which `RequiresRefresh` skips. Either
/// way the photo's own size follows the rewritten file.
#[rstest::rstest]
#[case::validation_only(MetadataRefreshMode::ValidationOnly, false)]
#[case::no_stored_date(MetadataRefreshMode::Default, true)]
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_photo_is_read_again_by_its_change_monitor(
    #[case] mode: MetadataRefreshMode,
    #[case] unset_date: bool,
) {
    let library = Library::new().await;
    library.scanner.scan_all().await.expect("scan");
    let read = || async {
        let row = library
            .items
            .retrieve_item(library.id())
            .await
            .expect("read the photo")
            .expect("the photo's row");
        (row.width, row.height)
    };
    assert_eq!(read().await, (Some(40), Some(60)));
    if unset_date {
        let mut row = library
            .items
            .retrieve_item(library.id())
            .await
            .expect("read the photo")
            .expect("the photo's row");
        row.date_modified = None;
        library
            .persistence
            .save_items(std::slice::from_ref(&row))
            .await
            .expect("unset DateModified");
        library.edit_keeping_mtime();
    } else {
        write_photo(&library.photo, 90, 30, BLUE);
        library.touch();
    }

    let options = MetadataRefreshOptions {
        metadata_refresh_mode: mode,
        image_refresh_mode: mode,
        ..MetadataRefreshOptions::default()
    };
    library
        .scanner
        .scan_with(None, &options)
        .await
        .expect("rescan");
    assert_eq!(read().await, (Some(90), Some(30)));

    // The read stored the file's date, so the monitor settles.
    let before = library.measured();
    library
        .scanner
        .scan_with(None, &options)
        .await
        .expect("rescan");
    assert_eq!(library.measured(), before, "a settled photo is not read");
}

/// One EXIF IFD at `at`: `rows` of a tag, a type, a count and the value's
/// bytes, those over four bytes placed after the IFD.
fn ifd(at: usize, rows: &[(u16, u16, u32, Vec<u8>)]) -> Vec<u8> {
    let mut values_at = at + 2 + 12 * rows.len() + 4;
    let mut out = u16::try_from(rows.len())
        .expect("rows")
        .to_be_bytes()
        .to_vec();
    let mut values = Vec::new();
    for (tag, kind, count, value) in rows {
        out.extend_from_slice(&tag.to_be_bytes());
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&count.to_be_bytes());
        if value.len() <= 4 {
            let mut inline = value.clone();
            inline.resize(4, 0);
            out.extend_from_slice(&inline);
        } else {
            out.extend_from_slice(&u32::try_from(values_at).expect("offset").to_be_bytes());
            values_at += value.len();
            values.extend_from_slice(value);
        }
    }
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&values);
    out
}

/// Gives the photo at `path` an EXIF block with a camera, an exposure, a GPS
/// position, a rating of 4 and the comment "From the file".
fn add_exif(path: &Path) {
    let rational = |values: &[(u32, u32)]| {
        values
            .iter()
            .flat_map(|(n, d)| [n.to_be_bytes(), d.to_be_bytes()])
            .flatten()
            .collect::<Vec<u8>>()
    };
    let one = |n: u32, d: u32| rational(&[(n, d)]);
    let long = |at: usize| u32::try_from(at).expect("offset").to_be_bytes().to_vec();
    let mut tiff = b"MM\0\x2a\0\0\0\0".to_vec();
    let exif_at = tiff.len();
    tiff.extend(ifd(
        exif_at,
        &[
            (0x829a, 5, 1, one(1, 250)),  // ExposureTime
            (0x8827, 3, 1, vec![1, 144]), // ISO 400
            (0x9201, 10, 1, one(8, 1)),   // ShutterSpeedValue
            (0x9202, 5, 1, one(4, 1)),    // ApertureValue
            (0x920a, 5, 1, one(50, 1)),   // FocalLength
        ],
    ));
    let gps_at = tiff.len();
    tiff.extend(ifd(
        gps_at,
        &[
            (0x0001, 2, 2, b"N\0".to_vec()),
            (0x0002, 5, 3, rational(&[(51, 1), (30, 1), (0, 1)])),
            (0x0003, 2, 2, b"W\0".to_vec()),
            (0x0004, 5, 3, rational(&[(0, 1), (7, 1), (30, 1)])),
            (0x0005, 1, 1, vec![0]),
            (0x0006, 5, 1, one(35, 1)),
        ],
    ));
    let ifd0_at = tiff.len();
    tiff.extend(ifd(
        ifd0_at,
        &[
            (0x010e, 2, 14, b"From the file\0".to_vec()), // ImageDescription
            (0x010f, 2, 5, b"ACME\0".to_vec()),           // Make
            (0x0110, 2, 3, b"X1\0".to_vec()),             // Model
            (0x0112, 3, 1, vec![0, 6]),                   // Orientation
            (0x0131, 2, 5, b"FW 1\0".to_vec()),           // Software
            (0x4746, 3, 1, vec![0, 4]),                   // Rating
            (0x8769, 4, 1, long(exif_at)),
            (0x8825, 4, 1, long(gps_at)),
        ],
    ));
    tiff[4..8].copy_from_slice(&long(ifd0_at));

    add_segment(path, &[b"Exif\0\0", tiff.as_slice()].concat());
}

/// Puts an APP1 segment holding `data` first in the JPEG at `path`.
fn add_segment(path: &Path, data: &[u8]) {
    let plain = std::fs::read(path).expect("read the photo");
    let length = u16::try_from(data.len() + 2).expect("a segment");
    let segment = [&b"\xff\xe1"[..], &length.to_be_bytes(), data].concat();
    std::fs::write(path, [&plain[..2], &segment, &plain[2..]].concat()).expect("write the photo");
}

/// The EXIF fields in the row's `Data`, by name.
fn exif_keys(row: &BaseItemEntity) -> Vec<String> {
    let data: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(row.data.as_deref().unwrap_or("{}")).expect("json");
    let mut keys: Vec<String> = data
        .into_iter()
        .filter(|(key, value)| {
            !value.is_null()
                && [
                    "CameraMake",
                    "CameraModel",
                    "Software",
                    "ExposureTime",
                    "FocalLength",
                    "Orientation",
                    "Aperture",
                    "ShutterSpeed",
                    "Latitude",
                    "Longitude",
                    "Altitude",
                    "IsoSpeedRating",
                ]
                .contains(&key.as_str())
        })
        .map(|(key, _)| key)
        .collect();
    keys.sort_unstable();
    keys
}

/// A library whose photo was scanned with the tags [`add_exif`] writes.
async fn tagged_library() -> Library {
    let library = Library::new().await;
    add_exif(&library.photo);
    set_last_write_time(&library.photo, first_write());
    library.scanner.scan_all().await.expect("scan");
    let row = library.row().await;
    assert_eq!(exif_keys(&row).len(), 12, "the first scan reads every tag");
    assert_eq!(row.overview.as_deref(), Some("From the file"));
    assert_eq!(row.community_rating, Some(4.0));
    library
}

/// Refreshes the photo alone with `options`, as `POST /Items/{id}/Refresh`
/// does.
async fn refresh_alone(library: &Library, options: &MetadataRefreshOptions) {
    let path = library.photo.to_string_lossy().into_owned();
    library
        .scanner
        .scan_target(
            &ScanTarget::Items(vec![path]),
            ScanRun::new(options, options, &ScanCancel::new()).with_passes(ScanPasses::Touched),
        )
        .await
        .expect("refresh the photo");
}

/// gl-1986: upstream's `PhotoProvider` assigns every field but the aperture,
/// the shutter speed, the dates and the name whether the file has the tag or
/// not (`PhotoProvider.cs:92-143`), so a photo stripped of its tags loses its
/// position, camera, rating and comment on the next read, whichever refresh
/// that is.
#[rstest::rstest]
#[case::a_scan_of_the_changed_file(None, false)]
#[case::search_for_missing_metadata(Some(false), false)]
#[case::replace_all_metadata(Some(true), false)]
#[case::the_photo_alone(Some(false), true)]
#[case::the_photo_alone_replacing_all(Some(true), true)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stripped_photo_loses_the_tags_its_file_lost(
    #[case] full: Option<bool>,
    #[case] alone: bool,
) {
    let library = tagged_library().await;
    write_photo(&library.photo, 40, 60, RED);
    library.touch();
    let options = full.map_or_else(MetadataRefreshOptions::default, |replace_all_metadata| {
        MetadataRefreshOptions {
            replace_all_metadata,
            ..full_refresh()
        }
    });
    if alone {
        refresh_alone(&library, &options).await;
    } else {
        library
            .scanner
            .scan_with(None, &options)
            .await
            .expect("rescan");
    }

    let row = library.row().await;
    assert_eq!(exif_keys(&row), ["Aperture", "ShutterSpeed"]);
    assert_eq!(row.overview.as_deref().unwrap_or_default(), "");
    assert_eq!(row.community_rating, None);
    assert_eq!((row.width, row.height), (Some(40), Some(60)));
}

/// gl-1986: only a file that was read says what the photo no longer holds. A
/// photo that does not open and one whose item is locked keep every stored
/// value.
#[rstest::rstest]
#[case::unreadable(true, false, false)]
#[case::unreadable_replacing_all(true, false, true)]
#[case::locked(false, true, false)]
#[case::locked_replacing_all(false, true, true)]
#[tokio::test(flavor = "multi_thread")]
async fn a_photo_that_is_not_read_keeps_its_tags(
    #[case] unreadable: bool,
    #[case] locked: bool,
    #[case] replace_all: bool,
) {
    let library = tagged_library().await;
    if locked {
        library.lock().await;
    }
    if unreadable {
        std::fs::write(&library.photo, b"not a photo").expect("write");
    } else {
        write_photo(&library.photo, 40, 60, RED);
    }
    library.touch();
    let options = if replace_all {
        full_refresh()
    } else {
        MetadataRefreshOptions::default()
    };
    library
        .scanner
        .scan_with(None, &options)
        .await
        .expect("rescan");

    let row = library.row().await;
    assert_eq!(exif_keys(&row).len(), 12);
    assert_eq!(row.overview.as_deref(), Some("From the file"));
    assert_eq!(row.community_rating, Some(4.0));
}

/// gl-1986: a user's overview and rating stand while the photo is not read
/// again, and give way to the file's once it is, as upstream's do: a scan of
/// the changed file, or "search for missing metadata" on the photo. A locked
/// overview stands either way: `PhotoProvider` checks the name's lock alone,
/// which loses a text the user locked, so that is not ported.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn a_users_edit_stands_until_the_photo_is_read_again(
    #[values(false, true)] overview_locked: bool,
    #[values(false, true)] stripped: bool,
) {
    let library = tagged_library().await;
    library
        .edit(|row| {
            row.overview = Some("Mine".to_owned());
            row.community_rating = Some(9.0);
        })
        .await;
    if overview_locked {
        library
            .persistence
            .replace_locked_fields(library.id(), &[MetadataField::Overview.json_value()])
            .await
            .expect("lock the overview");
    }
    library.scanner.scan_all().await.expect("rescan");
    let row = library.row().await;
    assert_eq!(row.overview.as_deref(), Some("Mine"));
    assert_eq!(row.community_rating, Some(9.0));

    let (comment, rating) = if stripped {
        write_photo(&library.photo, 40, 60, RED);
        library.touch();
        library.scanner.scan_all().await.expect("rescan");
        ("", None)
    } else {
        let missing = MetadataRefreshOptions {
            replace_all_metadata: false,
            ..full_refresh()
        };
        refresh_alone(&library, &missing).await;
        ("From the file", Some(4.0))
    };
    let row = library.row().await;
    let overview = if overview_locked { "Mine" } else { comment };
    assert_eq!(row.overview.as_deref().unwrap_or_default(), overview);
    assert_eq!(row.community_rating, rating);
}

/// gl-1986: Jellyfin reads the rating and the camera from the XMP packet before
/// the EXIF. Ferrofin does not read them there yet (gl-1975), so a stored one
/// stays while the packet names it; a position, which TagLib# reads from the
/// EXIF alone, still goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_field_the_xmp_packet_names_is_not_taken_as_gone() {
    let library = tagged_library().await;
    write_photo(&library.photo, 40, 60, RED);
    add_segment(
        &library.photo,
        b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\
          <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
          <rdf:Description xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmp:Rating=\"4\" \
          xmlns:tiff=\"http://ns.adobe.com/tiff/1.0/\" tiff:Make=\"ACME\"/></rdf:RDF></x:xmpmeta>",
    );
    library.touch();
    library.scanner.scan_all().await.expect("rescan");

    let row = library.row().await;
    assert_eq!(exif_keys(&row), ["Aperture", "CameraMake", "ShutterSpeed"]);
    assert_eq!(row.community_rating, Some(4.0));
}

/// gl-1986: Jellyfin cannot open a WebP, so a user's overview and rating stand
/// on one without its own, whichever refresh runs. The EXIF it holds is read
/// (gl-1614), and goes once the file has lost it.
#[rstest::rstest]
#[case::without_a_comment(false, "Mine")]
#[case::with_one(true, "From the file")]
#[tokio::test(flavor = "multi_thread")]
async fn a_webp_keeps_the_users_overview_and_rating_it_lacks(
    #[case] with_comment: bool,
    #[case] overview: &str,
) {
    let mut library = Library::new().await;
    std::fs::remove_file(&library.photo).expect("remove");
    library.photo.set_extension("webp");
    write_photo(&library.photo, 40, 60, RED);
    if with_comment {
        let description = (0x010e, 2, 14, b"From the file\0".to_vec());
        let make = (0x010f, 2, 5, b"ACME\0".to_vec());
        let ifd0 = ifd(8, &[description, make]);
        let tiff = [b"MM\0\x2a\0\0\0\x08".to_vec(), ifd0].concat();
        let mut webp = std::fs::read(&library.photo).expect("read the photo");
        webp.extend_from_slice(b"EXIF");
        webp.extend_from_slice(&u32::try_from(tiff.len()).expect("a length").to_le_bytes());
        webp.extend_from_slice(&tiff);
        let size = u32::try_from(webp.len() - 8).expect("a length");
        webp[4..8].copy_from_slice(&size.to_le_bytes());
        std::fs::write(&library.photo, webp).expect("write the photo");
    }
    library.scanner.scan_all().await.expect("scan");
    library
        .edit(|row| {
            row.overview = Some("Mine".to_owned());
            row.community_rating = Some(9.0);
        })
        .await;
    library
        .scanner
        .scan_with(None, &full_refresh())
        .await
        .expect("refresh");

    let row = library.row().await;
    assert_eq!(row.overview.as_deref(), Some(overview));
    assert_eq!(row.community_rating, Some(9.0));
    assert_eq!(exif_keys(&row).len(), usize::from(with_comment));

    write_photo(&library.photo, 40, 60, RED);
    library.touch();
    library.scanner.scan_all().await.expect("rescan");
    let row = library.row().await;
    assert_eq!(row.overview.as_deref(), Some(overview));
    assert_eq!(row.community_rating, Some(9.0));
    assert_eq!(exif_keys(&row), Vec::<String>::new());
}
