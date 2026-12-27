//! The artwork a Kodi NFO declares (gl-74, gl-1818): an `<actor><thumb>`
//! photo, and an item's `<thumb>` and `<fanart><thumb>`, by URL or by local
//! file.
//!
//! Upstream's NFO reader keeps an actor's `<thumb>` as the credit's
//! `PersonInfo.ImageUrl` (`XmlReaderExtensions.GetPersonFromXmlNode`), and
//! `LibraryManager.SavePeopleMetadataAsync` gives it to a person who has no
//! Primary image yet. The item's own artwork URLs are its
//! `localItem.RemoteImages` (`BaseNfoParser.FetchThumbNode`), which
//! `MetadataService.RefreshWithProviders` saves for each type the item has
//! no image of, or is replacing, before the image providers run; the types
//! it saved are taken out of what those providers replace
//! (`UpdateReplaceImages`). The files it names are its `localItem.Images`,
//! which `ItemImageProvider.MergeImages` puts in place of the item's.

use std::path::Path;
use std::sync::{Arc, Mutex};

use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType};
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::options::ItemImageInfo;
use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRepository, PeopleRepository};
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
use uuid::Uuid;

use super::LibraryScanner;
use crate::file_system::FerrofinFileSystem;
use crate::item_persistence_service::FerrofinItemPersistenceService;
use crate::item_type_lookup::{IdDerivation, derive_item_id};
use crate::people_repository::FerrofinPeopleRepository;
use crate::virtual_folder_manager::FerrofinVirtualFolderManager;

/// Bytes that start like a PNG, which is all a download checks.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nIMAGE";

/// Bytes that start like a GIF: TheMovieDb's poster, told apart from the
/// NFO's PNG.
const GIF: &[u8] = b"GIF89aTMDB";

/// An image host on loopback: `/png/…` answers a PNG as `image/png`,
/// `/html/…` the same bytes as `text/html`, and `/img/…` (TheMovieDb's image
/// root) a GIF. Under `/heat` it is TheMovieDb's API for Heat (TMDB 949),
/// with one poster, and under `/cast` the same with one cast member and one
/// backdrop; under `/audiodb` TheAudioDB with a thumb for every album and
/// artist; everything else (TheMovieDb under `/tmdb`) 404. Returns its base
/// URL and every request line.
fn spawn_image_host() -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read as _, Write as _};
    // Images are served on loopback, which downloads refuse by default.
    ferrofin_providers::destination::test_support::allow_loopback_images();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let audiodb = format!(
        r#"{{"artists":[{{"strArtistThumb":"http://{addr}/img/artist.gif"}}],"album":[{{"strAlbumThumb":"http://{addr}/img/album.gif"}}]}}"#
    );
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let line = request.lines().next().unwrap_or_default().to_owned();
            log.lock().expect("log").push(line.clone());
            let (status, content_type, body): (&str, &str, &[u8]) = if line.contains("/png/") {
                ("200 OK", "image/png", PNG)
            } else if line.contains("/html/") {
                ("200 OK", "text/html", PNG)
            } else if line.contains("/img/") {
                ("200 OK", "image/gif", GIF)
            } else if line.contains("/audiodb/") {
                ("200 OK", "application/json", audiodb.as_bytes())
            } else if line.contains("/cast/movie/949/images") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"posters":[],"backdrops":[{"file_path":"/tmdb-backdrop.gif","width":1920,"height":1080}],"logos":[]}"#,
                )
            } else if line.contains("/cast/movie/949") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"id":949,"title":"Heat","release_date":"1995-12-15","videos":{"results":[]},"credits":{"cast":[{"id":5,"name":"Ada Lovelace","character":"Herself","profile_path":"/ada.gif"}],"crew":[]}}"#,
                )
            } else if line.contains("/heat/search/movie") || line.contains("/cast/search/movie") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"results":[{"id":949,"title":"Heat","release_date":"1995-12-15"}]}"#,
                )
            } else if line.contains("/heat/movie/949/images") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"posters":[{"file_path":"/tmdb-poster.gif","width":1000,"height":1500}],"backdrops":[],"logos":[]}"#,
                )
            } else if line.contains("/heat/movie/949") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"id":949,"title":"Heat","release_date":"1995-12-15","videos":{"results":[]},"credits":{"cast":[],"crew":[]}}"#,
                )
            } else {
                ("404 Not Found", "application/json", b"{}")
            };
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(body);
        }
    });
    (format!("http://{addr}"), requests)
}

/// One movie, `Heat (1995)/Heat (1995).mkv`, with its `Heat (1995).nfo`, in
/// an in-memory Movies library with default options (but for
/// [`saving_local_metadata`](Self::saving_local_metadata)), and the image
/// host; or, with [`music`](Self::music), one artist with one album.
struct Fixture {
    tmp: tempfile::TempDir,
    items: Arc<dyn ItemRepository>,
    people: Arc<FerrofinPeopleRepository>,
    vf: Arc<dyn VirtualFolderManager>,
    persistence: Arc<FerrofinItemPersistenceService>,
    host: String,
    /// Every request line the host answered.
    requests: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    /// The library, its movie's NFO written by `nfo` from the host's URL.
    async fn new(nfo: impl FnOnce(&str) -> String) -> Self {
        Self::saving_local_metadata(false, nfo).await
    }

    /// [`new`](Self::new), with the library's "Save artwork into media
    /// folders" (`SaveLocalMetadata`) set to `save_local`.
    async fn saving_local_metadata(save_local: bool, nfo: impl FnOnce(&str) -> String) -> Self {
        Self::movie_library(save_local, |host, _| nfo(host)).await
    }

    /// [`new`](Self::new), its NFO written by `nfo` from the art folder: one
    /// outside the library holding `poster.png`, `fanart.png` and `ada.PNG`.
    async fn with_art(save_local: bool, nfo: impl FnOnce(&Path) -> String) -> Self {
        Self::movie_library(save_local, |_, art| nfo(art)).await
    }

    async fn movie_library(save_local: bool, nfo: impl FnOnce(&str, &Path) -> String) -> Self {
        Self::library(CollectionTypeOptions::movies, save_local, |host, root| {
            let file = root.join("media/Heat (1995)/Heat (1995).mkv");
            std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
            std::fs::write(&file, b"").expect("movie");
            std::fs::write(file.with_extension("nfo"), nfo(host, &root.join("art"))).expect("nfo");
        })
        .await
    }

    /// A Music library of `Band/Album/01.mp3`, with an `artist.nfo` and an
    /// `album.nfo` holding the artwork `nfo` writes from the host's URL and
    /// the art folder.
    async fn music(nfo: impl Fn(&str, &Path) -> String) -> Self {
        Self::library(CollectionTypeOptions::music, false, |host, root| {
            let album = root.join("media/Band/Album");
            std::fs::create_dir_all(&album).expect("mkdir");
            std::fs::write(album.join("01.mp3"), b"").expect("track");
            let art = nfo(host, &root.join("art"));
            std::fs::write(
                album.join("album.nfo"),
                format!(
                    "<album><title>Album</title>\
                     <musicbrainzreleasegroupid>22222222-2222-4222-8222-222222222222</musicbrainzreleasegroupid>\
                     {art}</album>"
                ),
            )
            .expect("album nfo");
            std::fs::write(
                root.join("media/Band/artist.nfo"),
                format!(
                    "<artist><title>Band</title>\
                     <musicbrainzartistid>33333333-3333-4333-8333-333333333333</musicbrainzartistid>\
                     {art}</artist>"
                ),
            )
            .expect("artist nfo");
        })
        .await
    }

    /// A library of `kind` over `media`, whose files `files` writes from the
    /// host's URL and the temporary folder once the art folder is there.
    async fn library(
        kind: CollectionTypeOptions,
        save_local: bool,
        files: impl FnOnce(&str, &Path),
    ) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (host, requests) = spawn_image_host();
        let media = tmp.path().join("media");
        let art = tmp.path().join("art");
        std::fs::create_dir_all(&art).expect("mkdir");
        for name in ["poster.png", "fanart.png", "ada.PNG"] {
            std::fs::write(art.join(name), PNG).expect("art");
        }
        files(&host, tmp.path());
        let db = crate::test_support::test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("views"))
                .with_item_store(persistence.clone()),
        );
        vf.add_virtual_folder(
            "Library",
            Some(kind),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: media.to_string_lossy().into_owned(),
                }],
                save_local_metadata: save_local,
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("library");
        let items = crate::test_support::item_repository_over(db.clone());
        let people = Arc::new(
            FerrofinPeopleRepository::new(db).with_identity(
                IdDerivation::Jellyfin {
                    program_data_path: None,
                },
                tmp.path()
                    .join("metadata")
                    .join("People")
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
        Self {
            tmp,
            items,
            people,
            vf,
            persistence,
            host,
            requests,
        }
    }

    /// How many requests to the host began with `prefix`.
    fn asked_prefix(&self, prefix: &str) -> usize {
        let request = format!("GET {prefix}");
        self.requests
            .lock()
            .expect("log")
            .iter()
            .filter(|line| line.starts_with(&request))
            .count()
    }

    /// How many times the host was asked for `path`.
    fn asked(&self, path: &str) -> usize {
        let request = format!("GET {path} ");
        self.requests
            .lock()
            .expect("log")
            .iter()
            .filter(|line| line.starts_with(&request))
            .count()
    }

    /// A scanner over the library, TheMovieDb's API on the host (where it
    /// finds nothing).
    fn scanner(&self) -> LibraryScanner {
        self.scanner_with(
            ferrofin_providers::TmdbClient::new().with_base_url(&format!("{}/tmdb", self.host)),
        )
    }

    /// A scanner over the library whose TheMovieDb knows Heat and its poster.
    fn scanner_knowing_heat(&self) -> LibraryScanner {
        self.scanner_with(
            ferrofin_providers::TmdbClient::new()
                .with_base_url(&format!("{}/heat", self.host))
                .with_image_root(&format!("{}/img", self.host)),
        )
    }

    /// A scanner over the library whose TheMovieDb knows Heat's cast, with a
    /// photo of Ada Lovelace, and a backdrop.
    fn scanner_knowing_the_cast(&self) -> LibraryScanner {
        self.scanner_with(
            ferrofin_providers::TmdbClient::new()
                .with_base_url(&format!("{}/cast", self.host))
                .with_image_root(&format!("{}/img", self.host)),
        )
    }

    /// A scanner over the library with `tmdb` as its TheMovieDb client.
    fn scanner_with(&self, tmdb: ferrofin_providers::TmdbClient) -> LibraryScanner {
        LibraryScanner::new(
            Arc::clone(&self.vf),
            Arc::new(FerrofinFileSystem::new()),
            self.persistence.clone(),
        )
        .with_items(Arc::clone(&self.items))
        .with_people(self.people.clone() as Arc<dyn PeopleRepository>)
        .with_metadata(
            Arc::new(tmdb),
            self.tmp.path().join("metadata").join("library"),
        )
    }

    /// The image saver the server wires: the metadata directory of the
    /// application paths over the temporary folder.
    async fn saver(&self) -> Arc<ferrofin_providers::image_save::ImageFileSaver> {
        let root = self.tmp.path();
        let paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            root,
            root.join("log"),
            root.join("server-config"),
            root.join("cache"),
            root.join("web"),
        ));
        let configuration = Arc::new(
            crate::FerrofinServerConfigurationManager::load(paths)
                .await
                .expect("configuration"),
        );
        Arc::new(ferrofin_providers::image_save::ImageFileSaver::new(
            Arc::clone(&self.items),
            Arc::clone(&self.vf),
            configuration,
            root.join("metadata").join("library").into(),
        ))
    }

    /// The images of the person `name`.
    async fn person_images(&self, name: &str) -> Vec<ItemImageInfo> {
        let ids = self
            .people
            .find_person_item_ids(&[name.to_owned()])
            .await
            .expect("person ids");
        let Some(Some(id)) = ids.first().copied() else {
            panic!("no person {name}");
        };
        self.items.get_image_infos(id).await.expect("images")
    }

    /// The movie's folder.
    fn folder(&self) -> std::path::PathBuf {
        self.tmp.path().join("media").join("Heat (1995)")
    }

    /// `name` in the art folder.
    fn art(&self, name: &str) -> std::path::PathBuf {
        self.tmp.path().join("art").join(name)
    }

    /// Writes `xml` as the movie's NFO, read by the next scan.
    fn write_nfo(&self, xml: &str) {
        std::fs::write(self.folder().join("Heat (1995).nfo"), xml).expect("nfo");
        self.touch_nfo();
    }

    /// The movie's id.
    fn movie(&self) -> Uuid {
        let file = self.folder().join("Heat (1995).mkv");
        derive_item_id(BaseItemKind::Movie, &file.to_string_lossy()).expect("id")
    }

    /// The movie's images.
    async fn images(&self) -> Vec<ItemImageInfo> {
        self.items
            .get_image_infos(self.movie())
            .await
            .expect("images")
    }

    /// Completes the scanned movie, so that a rescan leaves its NFO alone: one
    /// with no runtime is probed on every scan, and one with no overview or
    /// trailer asks its providers again (D2).
    async fn complete_movie(&self) {
        let row = self.items.retrieve_item(self.movie()).await.expect("read");
        self.persistence
            .save_items(&[ferrofin_db::entities::base_items::BaseItemEntity {
                run_time_ticks: Some(102_000_000_000),
                overview: Some("A thief.".to_owned()),
                data: Some(r#"{"RemoteTrailers":[{"Url":"https://example/heat"}]}"#.to_owned()),
                ..row.expect("movie")
            }])
            .await
            .expect("save");
    }

    /// Dates the NFO an hour ahead, newer than the item's last save by more
    /// than the minute the reader allows, so the next scan reads it again.
    fn touch_nfo(&self) {
        std::fs::File::options()
            .write(true)
            .open(self.folder().join("Heat (1995).nfo"))
            .expect("nfo")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_hours(1))
            .expect("mtime");
    }
}

/// The stored images' types and bytes.
fn stored(images: &[ItemImageInfo]) -> Vec<(ImageType, Vec<u8>)> {
    images
        .iter()
        .map(|image| {
            (
                image.image_type,
                std::fs::read(&image.path).expect("stored file"),
            )
        })
        .collect()
}

/// An NFO actor's `<thumb>` URL becomes the person's Primary image, asked
/// for once; an actor with none, or with a `<thumb>` naming a file that is
/// not there, gets no image.
#[tokio::test(flavor = "multi_thread")]
async fn an_nfo_actors_thumb_becomes_their_photo() {
    let f = Fixture::new(|host| {
        format!(
            "<movie><title>Heat</title>\
             <actor><name>Ada Lovelace</name><thumb>{host}/png/ada.png</thumb></actor>\
             <actor><name>Bob Bit</name></actor>\
             <actor><name>Cy Path</name><thumb>/media/.actors/Cy_Path.png</thumb></actor>\
             </movie>"
        )
    })
    .await;

    Box::pin(f.scanner().scan_all()).await.expect("scan");

    assert_eq!(
        f.people
            .get_people_batch(&[f.movie()])
            .await
            .expect("cast")
            .remove(&f.movie())
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.name)
            .collect::<Vec<_>>(),
        ["Ada Lovelace", "Bob Bit", "Cy Path"],
        "the NFO's cast"
    );
    assert_eq!(
        stored(&f.person_images("Ada Lovelace").await),
        [(ImageType::Primary, PNG.to_vec())]
    );
    assert_eq!(f.asked("/png/ada.png"), 1);
    assert_eq!(f.person_images("Bob Bit").await, []);
    assert_eq!(f.person_images("Cy Path").await, []);
}

/// The NFO's poster and fanart URLs are saved as the movie's Primary and
/// Backdrop, with the art the scan downloads (the media folder is left
/// alone: the library does not save artwork into it).
#[tokio::test(flavor = "multi_thread")]
async fn an_nfos_poster_and_fanart_urls_become_the_items_artwork() {
    let f = Fixture::new(|host| {
        format!(
            "<movie><title>Heat</title><thumb aspect=\"poster\">{host}/png/poster.png</thumb>\
             <fanart><thumb>{host}/png/fanart.png</thumb></fanart></movie>"
        )
    })
    .await;

    Box::pin(f.scanner().scan_all()).await.expect("scan");

    let images = f.images().await;
    assert_eq!(
        stored(&images),
        [
            (ImageType::Primary, PNG.to_vec()),
            (ImageType::Backdrop, PNG.to_vec())
        ]
    );
    let metadata = f.tmp.path().join("metadata");
    assert!(
        images
            .iter()
            .all(|image| std::path::Path::new(&image.path).starts_with(&metadata)),
        "{images:?}"
    );
    let mut media: Vec<_> = std::fs::read_dir(f.folder())
        .expect("folder")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    media.sort();
    assert_eq!(media, ["Heat (1995).mkv", "Heat (1995).nfo"]);
    assert_eq!(
        (f.asked("/png/poster.png"), f.asked("/png/fanart.png")),
        (1, 1)
    );
}

/// A poster beside the movie is its Primary: the NFO's poster URL is never
/// asked for, and its fanart URL still fills the Backdrop.
#[tokio::test(flavor = "multi_thread")]
async fn a_poster_beside_the_movie_keeps_the_nfos_poster_url_from_being_asked() {
    let f = Fixture::new(|host| {
        format!(
            "<movie><title>Heat</title><thumb aspect=\"poster\">{host}/png/poster.png</thumb>\
             <fanart><thumb>{host}/png/fanart.png</thumb></fanart></movie>"
        )
    })
    .await;
    let sidecar = f.folder().join("poster.jpg");
    std::fs::write(&sidecar, b"\xFF\xD8\xFFsidecar").expect("sidecar");

    Box::pin(f.scanner().scan_all()).await.expect("scan");

    let images = f.images().await;
    assert_eq!(
        images
            .iter()
            .filter(|image| image.image_type == ImageType::Primary)
            .map(|image| image.path.as_str())
            .collect::<Vec<_>>(),
        [sidecar.to_string_lossy()]
    );
    assert_eq!(f.asked("/png/poster.png"), 0);
    assert_eq!(f.asked("/png/fanart.png"), 1);
}

/// Once the movie has the NFO's poster, a later read of the NFO does not
/// ask for it again.
#[tokio::test(flavor = "multi_thread")]
async fn an_nfo_url_is_not_asked_again_for_a_type_the_item_has() {
    let nfo = |host: &str, plot: &str| {
        format!(
            "<movie><title>Heat</title><plot>{plot}</plot>\
             <thumb aspect=\"poster\">{host}/png/poster.png</thumb></movie>"
        )
    };
    let f = Fixture::new(|host| nfo(host, "First.")).await;
    Box::pin(f.scanner().scan_all()).await.expect("scan");
    let first = f.images().await;
    std::fs::write(f.folder().join("Heat (1995).nfo"), nfo(&f.host, "Second.")).expect("nfo");
    f.touch_nfo();

    Box::pin(f.scanner().scan_all()).await.expect("rescan");

    let movie = f
        .items
        .retrieve_item(f.movie())
        .await
        .expect("read")
        .expect("movie");
    assert_eq!(
        movie.overview.as_deref(),
        Some("Second."),
        "the NFO was read again"
    );
    assert_eq!(f.asked("/png/poster.png"), 1);
    assert_eq!(
        stored(&f.images().await),
        [(ImageType::Primary, PNG.to_vec())]
    );
    assert_eq!(
        f.images()
            .await
            .into_iter()
            .map(|i| i.path)
            .collect::<Vec<_>>(),
        first.into_iter().map(|i| i.path).collect::<Vec<_>>()
    );
}

/// The NFO's poster stands against TheMovieDb's on a first scan, and
/// "Replace existing images" saves the NFO's again rather than TheMovieDb's:
/// the type the NFO filled is out of what the image providers replace.
#[tokio::test(flavor = "multi_thread")]
async fn replacing_images_keeps_the_nfos_poster_over_the_providers() {
    let f = Fixture::new(|host| {
        format!(
            "<movie><title>Heat</title><thumb aspect=\"poster\">{host}/png/poster.png</thumb></movie>"
        )
    })
    .await;
    Box::pin(f.scanner_knowing_heat().scan_all())
        .await
        .expect("scan");
    assert_eq!(
        stored(&f.images().await),
        [(ImageType::Primary, PNG.to_vec())],
        "the first scan"
    );
    let offered = f.asked_prefix("/heat/movie/949/images");
    assert!(offered > 0, "TheMovieDb offered its poster");

    let replace = MetadataRefreshOptions::for_item_refresh(
        MetadataRefreshMode::FullRefresh,
        MetadataRefreshMode::FullRefresh,
        false,
        true,
        false,
    );
    Box::pin(f.scanner_knowing_heat().scan_with(None, &replace))
        .await
        .expect("replace images");

    assert_eq!(
        stored(&f.images().await),
        [(ImageType::Primary, PNG.to_vec())]
    );
    assert_eq!(f.asked("/png/poster.png"), 2, "saved again");
    assert_eq!(
        f.asked_prefix("/heat/movie/949/images"),
        2 * offered,
        "TheMovieDb offered its poster again"
    );
    assert_eq!(f.asked_prefix("/img/"), 0, "and was never asked for it");
}

/// The control for the test above: a type the NFO names no URL for is still
/// filled by TheMovieDb, while the NFO's fanart is the Backdrop.
#[tokio::test(flavor = "multi_thread")]
async fn the_providers_still_fill_a_type_the_nfo_names_none_for() {
    let f = Fixture::new(|host| {
        format!(
            "<movie><title>Heat</title><fanart><thumb>{host}/png/fanart.png</thumb></fanart></movie>"
        )
    })
    .await;

    Box::pin(f.scanner_knowing_heat().scan_all())
        .await
        .expect("scan");

    let mut images = stored(&f.images().await);
    images.sort_by_key(|(image_type, _)| *image_type != ImageType::Primary);
    assert_eq!(
        images,
        [
            (ImageType::Primary, GIF.to_vec()),
            (ImageType::Backdrop, PNG.to_vec())
        ]
    );
}

/// An NFO URL that gives no image (a 404, a page that is no image, a host
/// that refuses the connection) is skipped, and fails no refresh, as
/// upstream catches its `HttpRequestException`: the movie is stamped
/// refreshed, where a failed provider request would leave it unstamped.
#[tokio::test(flavor = "multi_thread")]
async fn an_nfo_url_that_gives_no_image_is_skipped_and_fails_no_refresh() {
    ferrofin_providers::rate_limit::test_support::skip_backoff();
    // A loopback port nothing listens on: the connection is refused.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr");
    let f = Fixture::new(|host| {
        format!(
            "<movie><title>Heat</title><thumb aspect=\"poster\">{host}/html/poster.png</thumb>\
             <fanart><thumb>{host}/missing/fanart.png</thumb></fanart>\
             <thumb aspect=\"banner\">http://{closed}/banner.png</thumb></movie>"
        )
    })
    .await;

    Box::pin(f.scanner().scan_all()).await.expect("scan");

    assert_eq!(f.images().await, []);
    assert_eq!(
        (f.asked("/html/poster.png"), f.asked("/missing/fanart.png")),
        (1, 1)
    );
    let movie = f
        .items
        .retrieve_item(f.movie())
        .await
        .expect("read")
        .expect("movie");
    assert!(movie.date_last_refreshed.is_some(), "stamped");
}

/// The owner's rule (2026-10-17) for the NFO's artwork too: the image saver
/// puts it beside the movie only when the library saves artwork into media
/// folders, and otherwise leaves it in the server's metadata folder with the
/// media folder untouched.
#[rstest::rstest]
#[case::not_opted_in(false)]
#[case::opted_in(true)]
#[tokio::test(flavor = "multi_thread")]
async fn the_nfos_artwork_goes_into_the_media_folder_only_with_the_librarys_opt_in(
    #[case] save_local: bool,
) {
    let f = Fixture::saving_local_metadata(save_local, |host| {
        format!(
            "<movie><title>Heat</title><thumb aspect=\"poster\">{host}/png/poster.png</thumb></movie>"
        )
    })
    .await;

    Box::pin(f.scanner().with_image_saver(f.saver().await).scan_all())
        .await
        .expect("scan");

    let images = f.images().await;
    assert_eq!(stored(&images), [(ImageType::Primary, PNG.to_vec())]);
    let in_media = std::path::Path::new(&images[0].path).starts_with(f.folder());
    assert_eq!(in_media, save_local, "{images:?}");
    let media = std::fs::read_dir(f.folder()).expect("folder").count();
    assert_eq!(
        media,
        if save_local { 3 } else { 2 },
        "the mkv, the nfo, the poster"
    );
}

/// gl-1741: "Replace all metadata" with "Replace existing images" removes the
/// movie's artwork beside it before the pass supplies it afresh
/// (`RemoveImages`' `IsSaveLocalMetadataEnabled()` arm), only when the
/// library saves artwork into its media folders: then the NFO's poster
/// saved there and the user's `fanart.jpg` the movie lists go, and without
/// the opt-in the media folder is left as it is. A file the movie does not
/// list stays either way.
#[rstest::rstest]
#[case::not_opted_in(false)]
#[case::opted_in(true)]
#[tokio::test(flavor = "multi_thread")]
async fn replacing_all_images_removes_the_art_beside_the_movie_only_with_the_librarys_opt_in(
    #[case] save_local: bool,
) {
    let f = Fixture::saving_local_metadata(save_local, |host| {
        format!(
            "<movie><title>Heat</title><thumb aspect=\"poster\">{host}/png/poster.png</thumb></movie>"
        )
    })
    .await;
    let fanart = f.folder().join("fanart.jpg");
    let unlisted = f.folder().join("notes.txt");
    std::fs::write(&fanart, PNG).expect("fanart");
    std::fs::write(&unlisted, b"mine").expect("notes");
    let scanner = f.scanner().with_image_saver(f.saver().await);
    Box::pin(scanner.scan_all()).await.expect("scan");
    let images = f.images().await;
    let poster = images
        .iter()
        .find(|image| image.image_type == ImageType::Primary)
        .map(|image| std::path::PathBuf::from(&image.path))
        .expect("the NFO's poster");
    assert_eq!(poster.starts_with(f.folder()), save_local, "{images:?}");
    assert!(
        images
            .iter()
            .any(|image| image.image_type == ImageType::Backdrop
                && std::path::Path::new(&image.path) == fanart),
        "{images:?}"
    );

    let replace = MetadataRefreshOptions::for_item_refresh(
        MetadataRefreshMode::FullRefresh,
        MetadataRefreshMode::FullRefresh,
        true,
        true,
        false,
    );
    Box::pin(scanner.scan_with(None, &replace))
        .await
        .expect("replace all");

    assert_eq!(fanart.exists(), !save_local, "the listed fanart");
    assert!(unlisted.exists(), "a file the movie does not list stays");
    // The poster in the metadata folder goes either way and the NFO's is
    // saved again, unless the library saves local metadata: "Replace all
    // metadata" then reads no NFO (`MetadataService.cs:802-803`).
    assert_eq!(poster.exists(), !save_local, "{}", poster.display());
    assert_eq!(f.asked("/png/poster.png"), if save_local { 1 } else { 2 });
    let backdrops = f
        .images()
        .await
        .iter()
        .filter(|image| image.image_type == ImageType::Backdrop)
        .count();
    assert_eq!(backdrops, usize::from(!save_local));
}

/// The paths of `images` of `image_type`, sorted.
fn paths(images: &[ItemImageInfo], image_type: ImageType) -> Vec<&Path> {
    let mut paths: Vec<_> = images
        .iter()
        .filter(|image| image.image_type == image_type)
        .map(|image| Path::new(&image.path))
        .collect();
    paths.sort();
    paths
}

/// The refresh jellyfin-web's "Search for missing metadata" asks for, with
/// "Replace existing images" when `replace_images`.
fn full_refresh(replace_images: bool) -> MetadataRefreshOptions {
    MetadataRefreshOptions::for_item_refresh(
        MetadataRefreshMode::FullRefresh,
        MetadataRefreshMode::FullRefresh,
        false,
        replace_images,
        false,
    )
}

/// gl-1818: the files an NFO names are the movie's artwork, where they are:
/// its poster ahead of the `poster.jpg` beside the movie, its fanart with the
/// `fanart.jpg` there. A scan that does not read the NFO again takes the
/// poster found beside the movie and keeps both backdrops, until a file is
/// gone: Jellyfin 12.4 answers the same after each of these scans.
#[tokio::test(flavor = "multi_thread")]
async fn an_nfos_local_files_become_the_items_artwork_where_they_are() {
    let f = Fixture::with_art(false, |art| {
        format!(
            "<movie><title>Heat</title><thumb aspect=\"poster\">{0}/poster.png</thumb>\
             <fanart><thumb>{0}/fanart.png</thumb></fanart></movie>",
            art.display()
        )
    })
    .await;
    let (poster, fanart) = (f.folder().join("poster.jpg"), f.folder().join("fanart.jpg"));
    std::fs::write(&poster, PNG).expect("poster");
    std::fs::write(&fanart, PNG).expect("fanart");
    let mut backdrops = [fanart.clone(), f.art("fanart.png")];
    backdrops.sort();

    Box::pin(f.scanner().scan_all()).await.expect("scan");
    let images = f.images().await;
    assert_eq!(paths(&images, ImageType::Primary), [f.art("poster.png")]);
    assert_eq!(paths(&images, ImageType::Backdrop), backdrops);
    f.complete_movie().await;

    Box::pin(f.scanner().scan_all()).await.expect("rescan");
    let images = f.images().await;
    assert_eq!(paths(&images, ImageType::Primary), [poster.as_path()]);
    assert_eq!(paths(&images, ImageType::Backdrop), backdrops);
    assert!(f.art("poster.png").exists() && f.art("fanart.png").exists());

    std::fs::remove_file(f.art("fanart.png")).expect("remove");
    Box::pin(f.scanner().scan_all()).await.expect("scan");
    let images = f.images().await;
    assert_eq!(paths(&images, ImageType::Primary), [poster.as_path()]);
    assert_eq!(paths(&images, ImageType::Backdrop), [fanart.as_path()]);
}

/// A file an NFO named that is gone leaves no image, and the scans after the
/// one that finds it gone write nothing for the movie.
#[tokio::test(flavor = "multi_thread")]
async fn an_nfo_file_that_is_gone_is_dropped_once() {
    let f = Fixture::with_art(false, |art| {
        format!(
            "<movie><title>Heat</title><thumb>{}/poster.png</thumb></movie>",
            art.display()
        )
    })
    .await;
    Box::pin(f.scanner().scan_all()).await.expect("scan");
    f.complete_movie().await;
    Box::pin(f.scanner().scan_all()).await.expect("rescan");
    assert_eq!(
        paths(&f.images().await, ImageType::Primary),
        [f.art("poster.png")]
    );
    std::fs::remove_file(f.art("poster.png")).expect("remove");

    Box::pin(f.scanner().scan_all()).await.expect("scan");

    assert_eq!(f.images().await, []);
    let saved = |row: Option<ferrofin_db::entities::base_items::BaseItemEntity>| {
        row.expect("movie").date_last_saved
    };
    let dropped = saved(f.items.retrieve_item(f.movie()).await.expect("read"));
    Box::pin(f.scanner().scan_all()).await.expect("rescan");
    assert_eq!(f.images().await, []);
    assert_eq!(
        saved(f.items.retrieve_item(f.movie()).await.expect("read")),
        dropped
    );
}

/// The owner's rule (2026-12-23): an NFO names an existing file with an image
/// extension, nothing else, for the movie and for an actor alike.
/// `nfo_image_file` holds the whole table.
#[tokio::test(flavor = "multi_thread")]
async fn an_nfo_makes_no_image_of_a_file_that_is_not_one() {
    let refused = |art: &Path| {
        let file = |name: &str| art.join(name).to_string_lossy().into_owned();
        [
            "/etc/passwd".to_owned(),
            file("ferrofin.db"),
            file("directory.jpg"),
            file("missing.jpg"),
            file("poster.png.db"),
            format!("file://{}", file("poster.png")),
            file("link.jpg"),
        ]
    };
    let f = Fixture::with_art(false, |art| {
        for name in ["ferrofin.db", "poster.png.db", "secret.txt"] {
            std::fs::write(art.join(name), b"secret").expect("file");
        }
        std::fs::create_dir(art.join("directory.jpg")).expect("directory");
        #[cfg(unix)]
        std::os::unix::fs::symlink(art.join("secret.txt"), art.join("link.jpg")).expect("link");
        let aspects = [
            "poster",
            "banner",
            "clearlogo",
            "discart",
            "landscape",
            "clearart",
            "fanart",
        ];
        let thumbs = aspects
            .iter()
            .zip(refused(art))
            .map(|(aspect, path)| format!("<thumb aspect=\"{aspect}\">{path}</thumb>"))
            .collect::<Vec<_>>()
            .concat();
        let actors = refused(art)
            .iter()
            .enumerate()
            .map(|(n, path)| format!("<actor><name>Actor {n}</name><thumb>{path}</thumb></actor>"))
            .collect::<Vec<_>>()
            .concat();
        format!("<movie><title>Heat</title>{thumbs}{actors}</movie>")
    })
    .await;

    Box::pin(f.scanner().scan_all()).await.expect("scan");

    assert_eq!(f.images().await, []);
    for n in 0..refused(&f.art("")).len() {
        assert_eq!(f.person_images(&format!("Actor {n}")).await, [], "{n}");
    }
}

/// An actor's `<thumb>` naming a local file is their photo, where it is
/// (`SavePeopleMetadataAsync`), ahead of the provider's. Once that file is
/// gone, the next refresh of the movie gives them the provider's.
#[tokio::test(flavor = "multi_thread")]
async fn an_nfo_actors_local_photo_is_theirs_until_it_is_gone() {
    let f = Fixture::with_art(false, |art| {
        format!(
            "<movie><title>Heat</title><actor><name>Ada Lovelace</name>\
             <thumb>{}/ada.PNG</thumb></actor></movie>",
            art.display()
        )
    })
    .await;
    let scanner = f
        .scanner_knowing_the_cast()
        .with_image_saver(f.saver().await);

    Box::pin(scanner.scan_all()).await.expect("scan");
    Box::pin(scanner.scan_with(None, &full_refresh(false)))
        .await
        .expect("refresh");
    let photo = f.person_images("Ada Lovelace").await;
    assert_eq!(paths(&photo, ImageType::Primary), [f.art("ada.PNG")]);
    assert_eq!(photo.len(), 1);
    assert_eq!(
        f.asked("/img/original/ada.gif"),
        0,
        "the provider's was not asked"
    );

    std::fs::remove_file(f.art("ada.PNG")).expect("still there, and removed");
    Box::pin(scanner.scan_with(None, &full_refresh(false)))
        .await
        .expect("refresh");
    assert_eq!(
        stored(&f.person_images("Ada Lovelace").await),
        [(ImageType::Primary, GIF.to_vec())]
    );
}

/// A credit whose `<thumb>` names no file keeps the provider's photo, and an
/// NFO saver then writes that photo's own path there: reading it back changes
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_nfos_photo_path_keeps_the_providers_photo() {
    let nfo = |photo: &str| {
        format!(
            "<movie><title>Heat</title><actor><name>Ada Lovelace</name>\
             <thumb>{photo}</thumb></actor></movie>"
        )
    };
    let f = Fixture::new(|_| nfo("/media/.actors/Ada_Lovelace.jpg")).await;
    let scanner = f
        .scanner_knowing_the_cast()
        .with_image_saver(f.saver().await);
    Box::pin(scanner.scan_all()).await.expect("scan");
    let photo = f.person_images("Ada Lovelace").await;
    assert_eq!(stored(&photo), [(ImageType::Primary, GIF.to_vec())]);

    f.write_nfo(&nfo(&photo[0].path));
    Box::pin(scanner.scan_with(None, &full_refresh(false)))
        .await
        .expect("refresh");

    assert_eq!(f.person_images("Ada Lovelace").await, photo);
    assert_eq!(f.asked("/img/original/ada.gif"), 1, "asked once");
}

/// "Replace existing images" replaces an NFO's file by a provider's image,
/// unless the file is stored with the movie (`MergeImages`: "if image file is
/// stored with media, don't replace that later") or no provider has one. The
/// file itself is never touched, whichever folder the artwork is saved in.
#[rstest::rstest]
#[case::outside("art", true, false)]
#[case::outside_saving_beside_the_movie("art", true, true)]
#[case::of_a_person_saving_beside_the_movie("metadata/People/A/Ada", true, true)]
#[case::no_provider_has_one("art", false, false)]
#[case::stored_with_the_movie("media/Heat (1995)", true, false)]
#[tokio::test(flavor = "multi_thread")]
async fn replacing_images_replaces_an_nfos_file_only_outside_the_movies_folder(
    #[case] folder: &str,
    #[case] known: bool,
    #[case] save_local: bool,
) {
    let f = Fixture::movie_library(save_local, |_, art| {
        let folder = art.with_file_name(folder);
        std::fs::create_dir_all(&folder).expect("mkdir");
        std::fs::write(folder.join("nfo-art.png"), PNG).expect("art");
        format!(
            "<movie><title>Heat</title><thumb>{}/nfo-art.png</thumb></movie>",
            folder.display()
        )
    })
    .await;
    let named = f.tmp.path().join(folder).join("nfo-art.png");
    let beside = named.starts_with(f.folder());
    let scanner = if known {
        f.scanner_knowing_heat()
    } else {
        f.scanner()
    }
    .with_image_saver(f.saver().await);
    Box::pin(scanner.scan_all()).await.expect("scan");
    assert_eq!(
        paths(&f.images().await, ImageType::Primary),
        [named.as_path()]
    );

    Box::pin(scanner.scan_with(None, &full_refresh(true)))
        .await
        .expect("replace images");

    let images = f.images().await;
    if known && !beside {
        assert_eq!(stored(&images), [(ImageType::Primary, GIF.to_vec())]);
        assert_eq!(
            Path::new(&images[0].path).starts_with(f.folder()),
            save_local
        );
    } else {
        assert_eq!(paths(&images, ImageType::Primary), [named.as_path()]);
    }
    assert_eq!(std::fs::read(&named).expect("still there"), PNG);

    // A refresh of the images alone reads no NFO: what it named stays too.
    let images_only = MetadataRefreshOptions::for_item_refresh(
        MetadataRefreshMode::None,
        MetadataRefreshMode::FullRefresh,
        false,
        true,
        false,
    );
    if !known {
        Box::pin(scanner.scan_with(None, &images_only))
            .await
            .expect("replace images");
        assert_eq!(
            paths(&f.images().await, ImageType::Primary),
            [named.as_path()]
        );
    }
}

/// An NFO that names another item's image in the server's metadata folder
/// does not have the image saver move it beside the movie, nor does one that
/// spells the path of any other file through the movie's own art folder.
#[rstest::rstest]
#[case::of_another_item("metadata/library/ab/abcd", "")]
#[case::through_the_movies_art_folder("art", "own")]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_not_the_movies_stays_where_it_is(#[case] folder: &str, #[case] own: &str) {
    let f = Fixture::movie_library(true, |_, art| {
        let root = art.with_file_name("");
        std::fs::create_dir_all(root.join(folder)).expect("mkdir");
        std::fs::write(root.join(folder).join("other.png"), PNG).expect("poster");
        let from = if own.is_empty() {
            root
        } else {
            let movie = root.join("media/Heat (1995)/Heat (1995).mkv");
            let movie = derive_item_id(BaseItemKind::Movie, &movie.to_string_lossy()).expect("id");
            let own = crate::dynamic_images::own_art_dir(&root.join("metadata/library"), movie);
            std::fs::create_dir_all(&own).expect("mkdir");
            own.join("../../../..")
        };
        format!(
            "<movie><title>Heat</title><thumb>{}/{folder}/other.png</thumb></movie>",
            from.display()
        )
    })
    .await;
    let other = f.tmp.path().join(folder).join("other.png");

    Box::pin(f.scanner().with_image_saver(f.saver().await).scan_all())
        .await
        .expect("scan");

    assert_eq!(
        paths(&f.images().await, ImageType::Primary),
        [other.as_path()]
    );
    assert!(other.exists());
}

/// A provider's backdrop that replaced the NFO's file under "Replace existing
/// images" is the movie's only one; beside a `fanart.jpg` with the movie,
/// whose type is not replaced, the NFO's file stays, whether or not that
/// refresh reads the NFO.
#[rstest::rstest]
#[case::replaced(false, MetadataRefreshMode::FullRefresh)]
#[case::with_a_sidecar(true, MetadataRefreshMode::FullRefresh)]
#[case::with_a_sidecar_and_no_nfo_read(true, MetadataRefreshMode::None)]
#[tokio::test(flavor = "multi_thread")]
async fn replacing_images_replaces_an_nfos_backdrop(
    #[case] sidecar: bool,
    #[case] metadata: MetadataRefreshMode,
) {
    let f = Fixture::with_art(false, |art| {
        format!(
            "<movie><title>Heat</title><fanart><thumb>{}/fanart.png</thumb></fanart></movie>",
            art.display()
        )
    })
    .await;
    let beside = f.folder().join("fanart.jpg");
    if sidecar {
        std::fs::write(&beside, PNG).expect("fanart");
    }
    Box::pin(f.scanner().scan_all()).await.expect("scan");
    let replace = MetadataRefreshOptions::for_item_refresh(
        metadata,
        MetadataRefreshMode::FullRefresh,
        false,
        true,
        false,
    );

    Box::pin(f.scanner_knowing_the_cast().scan_with(None, &replace))
        .await
        .expect("replace images");

    let images = f.images().await;
    let backdrops = paths(&images, ImageType::Backdrop);
    let named = f.art("fanart.png");
    if sidecar {
        assert!(backdrops.contains(&beside.as_path()), "{backdrops:?}");
        assert!(backdrops.contains(&named.as_path()), "{backdrops:?}");
    } else {
        assert_eq!(stored(&images), [(ImageType::Backdrop, GIF.to_vec())]);
    }
    assert!(named.exists());
}

/// An `album.nfo`'s and an `artist.nfo`'s artwork is saved like a movie's:
/// ahead of TheAudioDB's on a first scan, and saved again rather than replaced
/// by it under "Replace existing images". A local file is taken where it is,
/// and one outside their folder is then TheAudioDB's to replace.
#[tokio::test(flavor = "multi_thread")]
async fn an_album_and_an_artist_take_their_nfos_artwork() {
    let f = Fixture::music(|host, art| {
        format!(
            "<thumb>{host}/png/poster.png</thumb>\
             <thumb aspect=\"clearlogo\">{}/poster.png</thumb>",
            art.display()
        )
    })
    .await;
    let scanner =
        f.scanner()
            .with_audiodb(Arc::new(ferrofin_providers::AudioDbClient::with_base_url(
                &format!("{}/audiodb", f.host),
            )));
    let band = f.tmp.path().join("media/Band");
    let id = |kind, path: &Path| derive_item_id(kind, &path.to_string_lossy()).expect("id");
    let ids = [
        id(BaseItemKind::MusicArtist, &band),
        id(BaseItemKind::MusicAlbum, &band.join("Album")),
    ];

    for (replace, asked) in [(false, 2), (true, 4)] {
        if replace {
            Box::pin(scanner.scan_with(None, &full_refresh(true)))
                .await
                .expect("replace images");
        } else {
            Box::pin(scanner.scan_all()).await.expect("scan");
        }
        for id in ids {
            let images = f.items.get_image_infos(id).await.expect("images");
            assert_eq!(
                stored(&images),
                [
                    (ImageType::Primary, PNG.to_vec()),
                    (ImageType::Logo, PNG.to_vec())
                ],
                "replacing: {replace}"
            );
            assert_eq!(paths(&images, ImageType::Logo), [f.art("poster.png")]);
        }
        assert!(f.asked_prefix("/audiodb/") > 0, "TheAudioDB answered");
        assert_eq!(f.asked("/png/poster.png"), asked, "replacing: {replace}");
        assert_eq!(f.asked_prefix("/img/"), 0, "replacing: {replace}");
    }
    for (nfo, root) in [("Album/album.nfo", "album"), ("artist.nfo", "artist")] {
        let nfo = band.join(nfo);
        let xml = std::fs::read_to_string(&nfo).expect("nfo");
        let ids = &xml[..xml.find("<thumb>").expect("thumb")];
        let file = f.art("poster.png");
        std::fs::write(
            &nfo,
            format!("{ids}<thumb>{}</thumb></{root}>", file.display()),
        )
        .expect("nfo");
    }
    Box::pin(scanner.scan_with(None, &full_refresh(false)))
        .await
        .expect("refresh");
    for id in ids {
        let images = f.items.get_image_infos(id).await.expect("images");
        assert_eq!(paths(&images, ImageType::Primary), [f.art("poster.png")]);
    }
    Box::pin(scanner.scan_with(None, &full_refresh(true)))
        .await
        .expect("replace images");
    for id in ids {
        let images = f.items.get_image_infos(id).await.expect("images");
        let primary: Vec<_> = stored(&images)
            .into_iter()
            .filter(|(image_type, _)| *image_type == ImageType::Primary)
            .collect();
        assert_eq!(primary, [(ImageType::Primary, GIF.to_vec())]);
    }
    assert!(f.art("poster.png").exists());
}
