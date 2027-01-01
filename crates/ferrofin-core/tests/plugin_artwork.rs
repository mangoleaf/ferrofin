//! A plugin's artwork, taken by the library scan and by the provider manager's
//! refresh of one item: which of the images it offers are downloaded, and when
//! it is asked at all.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id};
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinVirtualFolderManager,
    LibraryScanner,
};
use ferrofin_db::test_support::test_db;
use ferrofin_model::configuration::{ImageOption, LibraryOptions, MediaPathInfo, TypeOptions};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType};
use ferrofin_model::providers::RemoteImageInfo;
use ferrofin_providers::{LocalProviderManager, TmdbClient};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::persistence::ItemRepository;
use ferrofin_traits::providers::{
    DynamicMetadataLookup, DynamicMetadataProvider, DynamicMetadataResult, MetadataRefreshMode,
    MetadataRefreshOptions, ProviderManager as _,
};
use rstest::rstest;
use uuid::Uuid;

/// A plugin that offers `offers` of `types`. The address says what becomes of
/// a download: `gone:` gives no image, `down:` no answer, anything else an
/// image holding the address.
struct ArtDb {
    name: &'static str,
    types: Vec<ImageType>,
    offers: Vec<RemoteImageInfo>,
    asked: Mutex<Vec<DynamicMetadataLookup>>,
    downloaded: Mutex<Vec<String>>,
}

impl ArtDb {
    fn new(
        name: &'static str,
        types: &[ImageType],
        offers: &[(ImageType, &str, Option<i32>)],
    ) -> Arc<Self> {
        // The plugin host passes on no other.
        let declared = offers.iter().filter(|offer| types.contains(&offer.0));
        let offers = declared.map(|(type_, url, width)| RemoteImageInfo {
            type_: *type_,
            url: Some((*url).to_owned()),
            width: *width,
            ..RemoteImageInfo::default()
        });
        Arc::new(Self {
            name,
            types: types.to_vec(),
            offers: offers.collect(),
            asked: Mutex::default(),
            downloaded: Mutex::default(),
        })
    }

    fn asked(&self) -> Vec<DynamicMetadataLookup> {
        std::mem::take(&mut self.asked.lock().expect("asked"))
    }
}

#[async_trait::async_trait]
impl DynamicMetadataProvider for ArtDb {
    fn name(&self) -> &'static str {
        self.name
    }

    fn library_gated(&self) -> bool {
        true
    }

    async fn lookup(
        &self,
        _: &DynamicMetadataLookup,
    ) -> Result<Option<DynamicMetadataResult>, ServiceError> {
        Ok(None)
    }

    fn image_types(&self, kind: &str) -> &[ImageType] {
        if kind == "Movie" { &self.types } else { &[] }
    }

    async fn images(
        &self,
        item: &DynamicMetadataLookup,
    ) -> Result<Vec<RemoteImageInfo>, ServiceError> {
        self.asked.lock().expect("asked").push(item.clone());
        Ok(self.offers.clone())
    }

    async fn download_image(&self, url: &str) -> Result<Option<Vec<u8>>, ServiceError> {
        self.downloaded
            .lock()
            .expect("downloaded")
            .push(url.to_owned());
        match url.split_once(':') {
            Some(("gone", _)) => Ok(None),
            Some(("down", _)) => Err(ServiceError::backend("no answer")),
            _ => Ok(Some(format!("GIF89a{url}").into_bytes())),
        }
    }
}

/// Which refresh of the item runs.
#[derive(Debug, Clone, Copy)]
enum Route {
    Scan,
    Provider,
}

/// A French library of one movie, whose image fetchers are `RivalDb`, then
/// `ArtDb`. It was scanned before either plugin was there.
struct Library {
    _tmp: tempfile::TempDir,
    items: Arc<dyn ItemRepository>,
    scanner: LibraryScanner,
    providers: LocalProviderManager,
    movie: Uuid,
}

impl Library {
    async fn new(plugins: &[&Arc<ArtDb>], limits: &[(ImageType, i32, i32)]) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let file = root.join("media/Film [tmdbid-603]/Film [tmdbid-603].mkv");
        std::fs::create_dir_all(file.parent().expect("folder")).expect("folder");
        std::fs::write(&file, b"").expect("file");
        let db = test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let folders: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(root.join("default"))
                .with_item_store(persistence.clone()),
        );
        let image_options = limits.iter().map(|(type_, limit, min_width)| ImageOption {
            type_: *type_,
            limit: *limit,
            min_width: *min_width,
        });
        let options = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: root.join("media").to_string_lossy().into_owned(),
            }],
            preferred_metadata_language: Some("fr".to_owned()),
            metadata_country_code: Some("CA".to_owned()),
            type_options: vec![TypeOptions {
                type_: Some("Movie".to_owned()),
                image_fetchers: ["ArtDb", "RivalDb"].map(str::to_owned).to_vec(),
                image_fetcher_order: ["RivalDb", "ArtDb"].map(str::to_owned).to_vec(),
                image_options: image_options.collect(),
                ..TypeOptions::default()
            }],
            ..LibraryOptions::default()
        };
        folders
            .add_virtual_folder("Films", Some(CollectionTypeOptions::movies), &options)
            .await
            .expect("library");
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db,
            Arc::new(ItemTypeLookup::new()),
        ));
        let metadata = root.join("metadata");
        let scanner = || {
            LibraryScanner::new(
                Arc::clone(&folders),
                Arc::new(FerrofinFileSystem::new()),
                persistence.clone(),
            )
            .with_metadata_dir(metadata.clone())
            .with_items(Arc::clone(&items))
        };
        scanner().scan_all().await.expect("the first scan");
        let sources: Vec<_> = plugins
            .iter()
            .map(|plugin| Arc::clone(plugin) as Arc<dyn DynamicMetadataProvider>)
            .collect();
        Self {
            scanner: scanner().with_dynamic_providers(sources.clone()),
            providers: LocalProviderManager::new(Vec::new())
                .with_dynamic_providers(sources)
                .with_remote_images(Arc::new(TmdbClient::new()), Arc::clone(&items))
                .with_image_store(persistence.clone(), metadata)
                .with_virtual_folders(folders),
            _tmp: tmp,
            items,
            movie: derive_item_id(BaseItemKind::Movie, &file.to_string_lossy()).expect("id"),
        }
    }

    /// Searches for the movie's missing images, or replaces them all.
    async fn refresh(&self, route: Route, replace: bool) {
        let options = MetadataRefreshOptions::for_item_refresh(
            MetadataRefreshMode::None,
            MetadataRefreshMode::FullRefresh,
            false,
            replace,
            false,
        );
        match route {
            Route::Scan => {
                let scan = self.scanner.scan_with(None, &options);
                scan.await.expect("scan");
            }
            Route::Provider => {
                let refresh = self.providers.refresh_full_item(self.movie, &options);
                refresh.await.expect("refresh");
            }
        }
    }

    /// The movie's images: each type, and the address it was taken from.
    async fn images(&self) -> BTreeSet<(String, String)> {
        let stored = self.items.get_image_infos(self.movie).await;
        let images = stored.expect("images").into_iter().map(|image| {
            let content = std::fs::read_to_string(&image.path).expect("the image's file");
            (
                format!("{:?}", image.image_type),
                content.trim_start_matches("GIF89a").to_owned(),
            )
        });
        images.collect()
    }
}

fn images(expected: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    let owned = |(kind, url): &(&str, &str)| ((*kind).to_owned(), (*url).to_owned());
    expected.iter().map(owned).collect()
}

/// Each missing type takes the plugin's first image that the library's limit
/// and minimum width allow and that downloads; backdrops, as many as the limit
/// says. A type the library turned off is never downloaded.
#[rstest]
#[tokio::test]
async fn a_plugin_fills_the_types_an_item_lacks(
    #[values(Route::Scan, Route::Provider)] route: Route,
) {
    let plugin = ArtDb::new(
        "ArtDb",
        &[
            ImageType::Logo,
            ImageType::Banner,
            ImageType::Thumb,
            ImageType::Art,
            ImageType::Backdrop,
        ],
        &[
            (ImageType::Logo, "gone:logo", None),
            (ImageType::Logo, "logo", None),
            (ImageType::Logo, "second logo", None),
            (ImageType::Banner, "banner", Some(10)),
            // No answer: the next address would only wait as long again.
            (ImageType::Thumb, "down:thumb", None),
            (ImageType::Thumb, "thumb", None),
            (ImageType::Art, "art", None),
            (ImageType::Backdrop, "narrow", Some(1279)),
            (ImageType::Backdrop, "wide", Some(1280)),
            (ImageType::Backdrop, "unknown width", None),
            (ImageType::Backdrop, "one too many", None),
        ],
    );
    let library = Library::new(
        &[&plugin],
        &[
            (ImageType::Banner, 1, 0),
            (ImageType::Art, 0, 0),
            (ImageType::Backdrop, 2, 1280),
        ],
    )
    .await;
    library.refresh(route, false).await;

    assert_eq!(
        library.images().await,
        images(&[
            ("Logo", "logo"),
            ("Banner", "banner"),
            ("Backdrop", "wide"),
            ("Backdrop", "unknown width"),
        ])
    );
    let mut downloaded = plugin.downloaded.lock().expect("downloaded").clone();
    downloaded.sort();
    assert_eq!(
        downloaded,
        [
            "banner",
            "down:thumb",
            "gone:logo",
            "logo",
            "unknown width",
            "wide"
        ]
    );
    let [asked] = plugin.asked().try_into().expect("asked once");
    assert_eq!(
        (asked.item_id, asked.kind.as_str(), asked.name.as_str()),
        (library.movie, "Movie", "Film [tmdbid-603]")
    );
    assert_eq!(
        (asked.language.as_str(), asked.country.as_str()),
        ("fr", "CA")
    );
    assert_eq!(asked.provider_ids, [("Tmdb".to_owned(), "603".to_owned())]);
}

/// A plugin with nothing the item can take is not asked: not one that declares
/// no types, only turned-off ones, or only what the item already has. "Replace
/// all images" asks again.
#[rstest]
#[tokio::test]
async fn a_plugin_is_asked_only_for_what_an_item_can_take(
    #[values(Route::Scan, Route::Provider)] route: Route,
) {
    let offers = [
        (ImageType::Logo, "logo", None),
        (ImageType::Art, "art", None),
    ];
    for types in [&[][..], &[ImageType::Art]] {
        let plugin = ArtDb::new("ArtDb", types, &offers);
        let library = Library::new(&[&plugin], &[(ImageType::Art, 0, 0)]).await;
        library.refresh(route, false).await;
        library.refresh(route, true).await;
        assert!(plugin.asked().is_empty(), "{types:?}");
    }

    let plugin = ArtDb::new("ArtDb", &[ImageType::Logo], &offers);
    let library = Library::new(&[&plugin], &[(ImageType::Art, 0, 0)]).await;
    library.refresh(route, false).await;
    assert_eq!(library.images().await, images(&[("Logo", "logo")]));
    assert_eq!(plugin.asked().len(), 1);
    library.refresh(route, false).await;
    assert!(plugin.asked().is_empty(), "the logo is there");
    library.refresh(route, true).await;
    assert_eq!(plugin.asked().len(), 1, "replacing it");
    assert_eq!(library.images().await, images(&[("Logo", "logo")]));
}

/// The library's order decides between two plugins, and the second is asked
/// only for what the first left.
#[rstest]
#[tokio::test]
async fn plugins_supply_images_in_the_librarys_order(
    #[values(Route::Scan, Route::Provider)] route: Route,
) {
    let offers = |logo, banner| {
        [
            (ImageType::Logo, logo, None),
            (ImageType::Banner, banner, None),
        ]
    };
    let ours = offers("our logo", "our banner");
    let theirs = offers("their logo", "their banner");
    let (logo, banner) = (ImageType::Logo, ImageType::Banner);

    let first = ArtDb::new("RivalDb", &[logo], &theirs);
    let second = ArtDb::new("ArtDb", &[logo], &ours);
    let library = Library::new(&[&second, &first], &[(banner, 1, 0)]).await;
    library.refresh(route, false).await;
    assert_eq!(library.images().await, images(&[("Logo", "their logo")]));
    assert!(second.asked().is_empty(), "the first filled it");

    let second = ArtDb::new("ArtDb", &[logo, banner], &ours);
    let library = Library::new(&[&second, &first], &[(banner, 1, 0)]).await;
    library.refresh(route, false).await;
    assert_eq!(
        library.images().await,
        images(&[("Logo", "their logo"), ("Banner", "our banner")])
    );
}
