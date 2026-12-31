//! An image uploaded to an item while its refresh gathers artwork stays
//! (gl-2277), whichever refresh runs: the library scan's, for an item with a
//! file, its music pass for an album, or the provider manager's, for an item
//! without a file.
//!
//! The uploads land at a fixed point, not by timing: the stand-in for the
//! providers holds one of its answers back until the upload has been saved.

use std::collections::BTreeSet;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id};
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinServerApplicationPaths,
    FerrofinServerConfigurationManager, FerrofinVirtualFolderManager, LibraryScanner,
};
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::test_db;
use ferrofin_db::{Database, sql};
use ferrofin_model::configuration::{ImageOption, LibraryOptions, MediaPathInfo, TypeOptions};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType};
use ferrofin_model::providers::RemoteImageInfo;
use ferrofin_providers::image_save::ImageFileSaver;
use ferrofin_providers::{LocalProviderManager, TmdbClient};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::persistence::ItemRepository;
use ferrofin_traits::providers::{
    DynamicMetadataLookup, DynamicMetadataProvider, DynamicMetadataResult, MetadataRefreshMode,
    MetadataRefreshOptions, ProviderManager,
};
use rstest::rstest;
use uuid::Uuid;

/// What a test does while the stand-in holds one answer back.
type Action = Box<dyn FnOnce() + Send>;

/// A TheMovieDb stand-in for the movie 603, which has one poster, one backdrop
/// and one logo. Their content names the release of the artwork it serves, so
/// a test can tell a new download from the first one.
#[derive(Clone)]
struct Tmdb {
    base: String,
    release: Arc<AtomicUsize>,
    /// The path whose next answer waits for the action to end.
    held: Arc<Mutex<Option<(&'static str, Action)>>>,
    /// The artwork asked for, in order.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Tmdb {
    fn spawn() -> Self {
        // Images are served on loopback, which downloads refuse by default.
        ferrofin_providers::destination::test_support::allow_loopback_images();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let tmdb = Self {
            base: format!("http://{}", listener.local_addr().expect("address")),
            release: Arc::new(AtomicUsize::new(1)),
            held: Arc::default(),
            asked: Arc::default(),
        };
        let serving = tmdb.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let serving = serving.clone();
                std::thread::spawn(move || serving.answer(stream));
            }
        });
        tmdb
    }

    /// Runs what a test does while the answer for `path` is held back.
    fn reach(&self, path: &str) {
        let action = {
            let mut held = self.held.lock().expect("held");
            held.take_if(|(at, _)| *at == path)
                .map(|(_, action)| action)
        };
        if let Some(action) = action {
            action();
        }
    }

    /// The content of the image at `path`, as released now.
    fn image(&self, path: &str) -> String {
        format!("GIF89a{path} {}", self.release.load(Ordering::SeqCst))
    }

    fn answer(&self, mut stream: std::net::TcpStream) {
        let mut buffer = [0_u8; 4096];
        let count = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..count]).into_owned();
        let target = request.split_whitespace().nth(1).unwrap_or_default();
        let path = target.split('?').next().unwrap_or_default();
        // An image's address names its size too.
        let path = path.replace("/original/", "/");
        self.reach(&path);
        let (kind, body) = match path.as_str() {
            "/movie/603" => (
                "application/json",
                r#"{"id": 603, "title": "Film"}"#.to_owned(),
            ),
            "/movie/603/images" => (
                "application/json",
                r#"{"posters": [{"file_path": "/poster.jpg"}],
                    "backdrops": [{"file_path": "/backdrop.jpg"}],
                    "logos": [{"file_path": "/logo.jpg"}]}"#
                    .to_owned(),
            ),
            "/img/poster.jpg" | "/img/backdrop.jpg" | "/img/logo.jpg" => {
                self.asked.lock().expect("asked").push(path.clone());
                ("image/jpeg", self.image(&path))
            }
            _ => ("application/json", "{}".to_owned()),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

/// A plugin with one image for every item, served from the stand-in, and no
/// metadata.
struct Plugin {
    name: &'static str,
    image: (ImageType, &'static str),
    tmdb: Tmdb,
}

impl Plugin {
    /// [`Tmdb::reach`], off the runtime worker the test's action blocks on.
    async fn reach(&self, path: &'static str) {
        let tmdb = self.tmdb.clone();
        tokio::task::spawn_blocking(move || tmdb.reach(path))
            .await
            .expect("reached");
    }
}

#[async_trait::async_trait]
impl DynamicMetadataProvider for Plugin {
    fn name(&self) -> &str {
        self.name
    }

    fn library_gated(&self) -> bool {
        true
    }

    async fn lookup(
        &self,
        _: &DynamicMetadataLookup,
    ) -> Result<Option<DynamicMetadataResult>, ServiceError> {
        self.reach("/plugin").await;
        Ok(None)
    }

    fn image_types(&self, _: &str) -> &[ImageType] {
        std::slice::from_ref(&self.image.0)
    }

    async fn images(
        &self,
        _: &DynamicMetadataLookup,
    ) -> Result<Vec<RemoteImageInfo>, ServiceError> {
        Ok(vec![RemoteImageInfo {
            type_: self.image.0,
            url: Some(self.image.1.to_owned()),
            ..RemoteImageInfo::default()
        }])
    }

    async fn download_image(&self, _: &str) -> Result<Option<Vec<u8>>, ServiceError> {
        let path = self.image.1;
        self.reach(path).await;
        Ok(Some(self.tmdb.image(path).into_bytes()))
    }
}

/// What the library holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Media {
    /// A movie, with a poster, a backdrop and a logo from TheMovieDb.
    Movie,
    /// An album, with a poster and then a backdrop from two plugins.
    Album,
}

/// Which refresh of the item runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// The library scan's, as `POST /Items/{id}/Refresh` runs it.
    Scan,
    /// The provider manager's, as it refreshes an item without a file.
    Provider,
}

/// A scanned library of one item, with the first release of its artwork.
struct Library {
    tmp: tempfile::TempDir,
    items: Arc<dyn ItemRepository>,
    providers: Arc<LocalProviderManager>,
    scanner: LibraryScanner,
    media: Media,
    item: Uuid,
    db: Database,
    tmdb: Tmdb,
}

/// What `release` of TheMovieDb's image of a type holds.
fn downloaded(image_type: ImageType, release: usize) -> (String, String) {
    let name = match image_type {
        ImageType::Primary => "poster",
        ImageType::Backdrop => "backdrop",
        ImageType::Logo => "logo",
        other => panic!("no {other:?}"),
    };
    (
        format!("{image_type:?}"),
        format!("GIF89a/img/{name}.jpg {release}"),
    )
}

/// What an uploaded image of a type holds.
fn uploaded(image_type: ImageType) -> (String, String) {
    (
        format!("{image_type:?}"),
        format!("GIF89auploaded {image_type:?}"),
    )
}

impl Library {
    /// `beside` saves the artwork into the item's folder.
    // The whole stack, wired once, top to bottom.
    #[allow(clippy::too_many_lines)]
    async fn scanned(media: Media, beside: bool) -> Self {
        let tmdb = Tmdb::spawn();
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let (file, collection, kind, fetchers) = match media {
            Media::Movie => (
                "Film [tmdbid-603]/Film [tmdbid-603].mkv",
                CollectionTypeOptions::movies,
                BaseItemKind::Movie,
                vec!["TheMovieDb".to_owned()],
            ),
            Media::Album => (
                "Artist/Album/01.mp3",
                CollectionTypeOptions::music,
                BaseItemKind::MusicAlbum,
                vec!["Posters".to_owned(), "Backdrops".to_owned()],
            ),
        };
        let file = root.join("media").join(file);
        let folder = file.parent().expect("folder");
        std::fs::create_dir_all(folder).expect("folder");
        std::fs::write(&file, b"").expect("file");
        let path = if media == Media::Album {
            folder
        } else {
            file.as_path()
        };
        let item = derive_item_id(kind, &path.to_string_lossy()).expect("id");
        let db = test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let folders: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(root.join("default"))
                .with_item_store(persistence.clone()),
        );
        folders
            .add_virtual_folder(
                "Media",
                Some(collection),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: root.join("media").to_string_lossy().into_owned(),
                    }],
                    save_local_metadata: beside,
                    // Only the item's own kind has providers.
                    type_options: [format!("{kind:?}").as_str(), "MusicArtist", "Audio"]
                        .into_iter()
                        .zip([fetchers, Vec::new(), Vec::new()])
                        .map(|(type_, fetchers)| TypeOptions {
                            type_: Some(type_.to_owned()),
                            metadata_fetchers: fetchers.clone(),
                            image_fetcher_order: fetchers.clone(),
                            image_fetchers: fetchers,
                            image_options: [
                                ImageType::Primary,
                                ImageType::Backdrop,
                                ImageType::Logo,
                            ]
                            .map(|type_| ImageOption {
                                type_,
                                limit: 1,
                                min_width: 0,
                            })
                            .into(),
                            ..TypeOptions::default()
                        })
                        .collect(),
                    ..LibraryOptions::default()
                },
            )
            .await
            .expect("library");
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        let metadata = root.join("metadata");
        let paths = Arc::new(FerrofinServerApplicationPaths::new(
            root,
            root.join("log"),
            root.join("config"),
            root.join("cache"),
            root.join("web"),
        ));
        let configuration = Arc::new(
            FerrofinServerConfigurationManager::load(paths)
                .await
                .expect("configuration"),
        );
        let saver = Arc::new(ImageFileSaver::new(
            Arc::clone(&items),
            Arc::clone(&folders),
            configuration,
            metadata.clone().into(),
        ));
        let client = Arc::new(
            TmdbClient::new()
                .with_base_url(&tmdb.base)
                .with_image_root(&format!("{}/img", tmdb.base)),
        );
        let providers = Arc::new(
            LocalProviderManager::new(Vec::new())
                .with_remote_images(Arc::clone(&client), Arc::clone(&items))
                .with_image_store(persistence.clone(), metadata.clone())
                .with_image_saver(Arc::clone(&saver))
                .with_virtual_folders(Arc::clone(&folders)),
        );
        let scanner = LibraryScanner::new(
            folders,
            Arc::new(FerrofinFileSystem::new()),
            persistence.clone(),
        )
        .with_metadata(client, metadata)
        .with_items(Arc::clone(&items))
        .with_image_saver(saver)
        .with_metadata_savers(Arc::clone(&providers) as _)
        .with_dynamic_providers(vec![
            Arc::new(Plugin {
                name: "Posters",
                image: (ImageType::Primary, "/img/poster.jpg"),
                tmdb: tmdb.clone(),
            }),
            Arc::new(Plugin {
                name: "Backdrops",
                image: (ImageType::Backdrop, "/img/backdrop.jpg"),
                tmdb: tmdb.clone(),
            }),
        ]);
        scanner.scan_all().await.expect("first scan");
        let library = Self {
            tmp,
            items,
            providers,
            scanner,
            media,
            item,
            db,
            tmdb,
        };
        assert_eq!(library.images().await, library.release(1), "the first scan");
        library.tmdb.release.store(2, Ordering::SeqCst);
        library.tmdb.asked.lock().expect("asked").clear();
        library
    }

    /// Everything the providers have, as `release`.
    fn release(&self, release: usize) -> BTreeSet<(String, String)> {
        [ImageType::Primary, ImageType::Backdrop, ImageType::Logo]
            .into_iter()
            .filter(|image_type| self.media == Media::Movie || *image_type != ImageType::Logo)
            .map(|image_type| downloaded(image_type, release))
            .collect()
    }

    /// Every image file kept for the item, in its own folder and beside it.
    fn files(&self) -> BTreeSet<PathBuf> {
        fn walk(folder: &Path, files: &mut BTreeSet<PathBuf>) {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, files);
                } else if path
                    .extension()
                    .is_some_and(|ext| ext != "mkv" && ext != "mp3")
                {
                    files.insert(path);
                }
            }
        }
        let mut files = BTreeSet::new();
        walk(&self.tmp.path().join("media"), &mut files);
        walk(&self.tmp.path().join("metadata"), &mut files);
        files
    }

    /// The item's stored images as type and content. Each has its file, and
    /// no image file is left that none of them names.
    async fn images(&self) -> BTreeSet<(String, String)> {
        let stored = self.items.get_image_infos(self.item).await.expect("images");
        let images: BTreeSet<_> = stored
            .iter()
            .map(|image| {
                let content = std::fs::read(&image.path)
                    .unwrap_or_else(|err| panic!("{} has no file: {err}", image.path));
                (
                    format!("{:?}", image.image_type),
                    String::from_utf8(content).expect("text"),
                )
            })
            .collect();
        assert_eq!(images.len(), stored.len(), "{stored:?}");
        let named: BTreeSet<_> = stored
            .iter()
            .map(|image| PathBuf::from(&image.path))
            .collect();
        assert_eq!(self.files(), named, "the files and what the item names");
        images
    }

    /// Makes `change` when the stand-in is next asked for `at`, before it
    /// answers.
    fn change_at<F: Future<Output = Result<(), ServiceError>>>(
        &self,
        at: &'static str,
        change: impl FnOnce(Arc<LocalProviderManager>, Uuid) -> F + Send + 'static,
    ) {
        let runtime = tokio::runtime::Handle::current();
        let providers = Arc::clone(&self.providers);
        let item = self.item;
        let action: Action = Box::new(move || {
            runtime.block_on(change(providers, item)).expect("change");
        });
        *self.tmdb.held.lock().expect("held") = Some((at, action));
    }

    /// Uploads an image of `image_type` at `at` ([`Self::change_at`]).
    fn upload_at(&self, at: &'static str, image_type: ImageType, mime: &'static str) {
        self.change_at(at, move |providers, item| async move {
            let (_, content) = uploaded(image_type);
            providers
                .save_image(item, content.as_bytes(), mime, image_type, None)
                .await
        });
    }

    /// Refreshes the item's images: "Replace all images" or only the missing
    /// ones, `all_metadata` with "Replace all metadata".
    async fn refresh(&self, route: Route, replace: bool, all_metadata: bool) {
        let options = MetadataRefreshOptions::for_item_refresh(
            if all_metadata {
                MetadataRefreshMode::FullRefresh
            } else {
                MetadataRefreshMode::None
            },
            MetadataRefreshMode::FullRefresh,
            all_metadata,
            replace,
            false,
        );
        match route {
            Route::Scan => {
                self.scanner
                    .scan_with(None, &options)
                    .await
                    .expect("refresh");
            }
            Route::Provider => self
                .providers
                .refresh_full_item(self.item, &options)
                .await
                .expect("refresh"),
        }
        assert!(
            self.tmdb.held.lock().expect("held").is_none(),
            "the refresh never asked for what was held back"
        );
    }

    /// `images` with `image` in the place of its type's.
    fn with(
        mut images: BTreeSet<(String, String)>,
        image: (String, String),
    ) -> BTreeSet<(String, String)> {
        images.retain(|(image_type, _)| *image_type != image.0);
        images.insert(image);
        images
    }
}

/// Whether "Replace all images" alone leaves the images: the scan does not
/// replace one stored with the media, unless it replaces all metadata too.
fn keeps_beside(route: Route, beside: bool) -> bool {
    route == Route::Scan && beside
}

/// Without an upload, "Replace all images" takes everything anew and a refresh
/// of the missing images only what the movie lacks.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_alone_replaces_and_fills(
    #[values(Route::Scan, Route::Provider)] route: Route,
    #[values(false, true)] beside: bool,
    #[values(false, true)] all_metadata: bool,
) {
    let library = Library::scanned(Media::Movie, beside).await;
    library.refresh(route, true, all_metadata).await;
    let release = if all_metadata || !keeps_beside(route, beside) {
        2
    } else {
        1
    };
    assert_eq!(library.images().await, library.release(release), "replaced");

    library
        .providers
        .delete_image(library.item, ImageType::Logo, None)
        .await
        .expect("delete");
    library.tmdb.release.store(3, Ordering::SeqCst);
    library.refresh(route, false, false).await;
    assert_eq!(
        library.images().await,
        Library::with(library.release(release), downloaded(ImageType::Logo, 3)),
        "filled"
    );
}

/// Every Backdrop the item had when the refresh started goes, with its file,
/// also where the refresh finds fewer (`ItemImageProvider.PruneImages`).
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_replaces_every_backdrop_the_item_had(
    #[values(Route::Scan, Route::Provider)] route: Route,
    #[values(false, true)] beside: bool,
) {
    let library = Library::scanned(Media::Movie, beside).await;
    library
        .providers
        .save_image(
            library.item,
            b"GIF89asecond",
            "image/png",
            ImageType::Backdrop,
            None,
        )
        .await
        .expect("a second backdrop");
    assert_eq!(library.images().await.len(), 4);

    library
        .refresh(route, true, keeps_beside(route, beside))
        .await;
    assert_eq!(library.images().await, library.release(2));
}

/// Images the scan could not read when it started are no uploads: it reads
/// them again, and replaces them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_read_of_the_stored_images_makes_no_uploads() {
    let library = Library::scanned(Media::Movie, false).await;
    let other = library.tmp.path().join("media/Second/Second.mkv");
    std::fs::create_dir_all(other.parent().expect("folder")).expect("folder");
    std::fs::write(&other, b"").expect("file");
    library.scanner.scan_all().await.expect("scan");
    // One row that cannot be read fails the read of its whole window.
    let other = derive_item_id(BaseItemKind::Movie, &other.to_string_lossy()).expect("id");
    sql::query(
        r#"INSERT INTO "BaseItemImageInfos"
           ("Id", "ItemId", "ImageType", "Path", "DateModified", "Width", "Height")
           VALUES (?1, ?2, 0, '/none.jpg', 'not a date', 0, 0)"#,
    )
    .bind(guid_to_db(Uuid::new_v4()))
    .bind(guid_to_db(other))
    .execute(library.db.writer())
    .await
    .expect("row");

    library.refresh(Route::Scan, true, false).await;
    assert_eq!(library.images().await, library.release(2));
}

/// An image uploaded while "Replace all images" runs stays, whether it lands
/// before its type's download or after it, and the rest is replaced. An upload
/// of the download's own format takes the same file name.
#[rstest]
#[case::before_any_download("/movie/603/images", ImageType::Primary, true)]
#[case::before_its_types_download("/img/poster.jpg", ImageType::Primary, false)]
#[case::before_its_types_download_all_metadata("/img/poster.jpg", ImageType::Primary, true)]
#[case::after_its_types_download("/img/logo.jpg", ImageType::Primary, false)]
#[case::after_its_types_download_all_metadata("/img/logo.jpg", ImageType::Primary, true)]
#[case::a_backdrop_before("/img/poster.jpg", ImageType::Backdrop, false)]
#[case::a_backdrop_during("/img/backdrop.jpg", ImageType::Backdrop, false)]
#[case::a_backdrop_after("/img/logo.jpg", ImageType::Backdrop, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_stays_while_all_images_are_replaced(
    #[case] at: &'static str,
    #[case] image_type: ImageType,
    #[case] all_metadata: bool,
    #[values(Route::Scan, Route::Provider)] route: Route,
    #[values(false, true)] beside: bool,
    #[values("image/jpeg", "image/png")] mime: &'static str,
) {
    let library = Library::scanned(Media::Movie, beside).await;
    library.upload_at(at, image_type, mime);
    let all_metadata = all_metadata || keeps_beside(route, beside);
    library.refresh(route, true, all_metadata).await;

    assert_eq!(
        library.images().await,
        Library::with(library.release(2), uploaded(image_type))
    );
    if at == "/img/logo.jpg" {
        let asked = library.tmdb.asked.lock().expect("asked").clone();
        assert_eq!(asked, ["/img/poster.jpg", "/img/backdrop.jpg", at]);
    }

    // It was the item's before the next refresh started.
    library.tmdb.release.store(3, Ordering::SeqCst);
    library.refresh(route, true, all_metadata).await;
    assert_eq!(library.images().await, library.release(3), "replaced again");
}

/// An image uploaded while a refresh fills in the missing ones stays: one of
/// the type being downloaded, and one of another type.
#[rstest]
#[case::the_missing_type(ImageType::Logo)]
#[case::another_type(ImageType::Primary)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_stays_while_missing_images_are_filled(
    #[case] image_type: ImageType,
    #[values(Route::Scan, Route::Provider)] route: Route,
    #[values(false, true)] beside: bool,
    #[values("image/jpeg", "image/png")] mime: &'static str,
) {
    let library = Library::scanned(Media::Movie, beside).await;
    library
        .providers
        .delete_image(library.item, ImageType::Logo, None)
        .await
        .expect("delete");
    library.upload_at("/img/logo.jpg", image_type, mime);
    library.refresh(route, false, false).await;

    let filled = Library::with(library.release(1), downloaded(ImageType::Logo, 2));
    assert_eq!(
        library.images().await,
        Library::with(filled, uploaded(image_type))
    );
}

/// A Backdrop the user replaces or deletes while a refresh fills in the
/// missing images does not come back, though the refresh read it before.
#[rstest]
#[case::scan(Media::Movie, Route::Scan, ImageType::Logo, "/img/logo.jpg")]
#[case::provider(Media::Movie, Route::Provider, ImageType::Logo, "/img/logo.jpg")]
#[case::music_pass(Media::Album, Route::Scan, ImageType::Primary, "/img/poster.jpg")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backdrop_replaced_or_deleted_meanwhile_stays_gone(
    #[case] media: Media,
    #[case] route: Route,
    #[case] missing: ImageType,
    #[case] at: &'static str,
    #[values(false, true)] beside: bool,
    #[values(false, true)] deleted: bool,
) {
    let library = Library::scanned(media, beside).await;
    library
        .providers
        .delete_image(library.item, missing, None)
        .await
        .expect("delete");
    let backdrop = ImageType::Backdrop;
    library.change_at(at, move |providers, item| async move {
        if deleted {
            return providers.delete_image(item, backdrop, Some(0)).await;
        }
        let (_, content) = uploaded(backdrop);
        providers
            .save_image(item, content.as_bytes(), "image/png", backdrop, Some(0))
            .await
    });
    library.refresh(route, false, false).await;

    let mut expected = Library::with(library.release(1), downloaded(missing, 2));
    if deleted {
        expected.remove(&downloaded(backdrop, 1));
    } else {
        expected = Library::with(expected, uploaded(backdrop));
    }
    assert_eq!(library.images().await, expected);
}

/// An upload stays for an album too, whose image providers run in the scan's
/// music pass, after the walk read its images: an image uploaded before that
/// pass, while it asks for metadata, or before or after its type's own provider
/// ran.
#[rstest]
#[case::no_upload(None, true)]
#[case::no_upload_images_only(None, false)]
#[case::while_the_metadata_is_fetched(Some(("/plugin", ImageType::Primary)), true)]
#[case::a_backdrop_while_the_metadata_is_fetched(Some(("/plugin", ImageType::Backdrop)), true)]
#[case::before_its_types_image(Some(("/img/poster.jpg", ImageType::Primary)), false)]
#[case::after_its_types_image(Some(("/img/backdrop.jpg", ImageType::Primary)), false)]
#[case::a_backdrop_before(Some(("/img/poster.jpg", ImageType::Backdrop)), false)]
#[case::a_backdrop_during(Some(("/img/backdrop.jpg", ImageType::Backdrop)), false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_stays_while_an_albums_images_are_replaced(
    #[case] upload: Option<(&'static str, ImageType)>,
    #[case] all_metadata: bool,
    #[values("image/gif", "image/png")] mime: &'static str,
) {
    let library = Library::scanned(Media::Album, false).await;
    if let Some((at, image_type)) = upload {
        library.upload_at(at, image_type, mime);
    }
    library.refresh(Route::Scan, true, all_metadata).await;

    let mut expected = library.release(2);
    if let Some((_, image_type)) = upload {
        expected = Library::with(expected, uploaded(image_type));
    }
    assert_eq!(library.images().await, expected);

    library.tmdb.release.store(3, Ordering::SeqCst);
    library.refresh(Route::Scan, true, false).await;
    assert_eq!(library.images().await, library.release(3), "replaced again");
}
