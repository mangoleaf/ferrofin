//! A series' TheTVDB artwork in a scan (jellyfin-plugin-tvdb `v24`,
//! `TvdbSeriesImageProvider.GetImages`): each artwork is saved as the type
//! TheTVDB's `/artwork/types` names it, and a list that cannot be read costs
//! that refresh its TheTVDB artwork only.

use std::io::{Read as _, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::configuration::{ImageOption, LibraryOptions, TypeOptions};
use ferrofin_model::entities::ImageType;
use ferrofin_providers::rate_limit::count_request_failures;
use ferrofin_traits::options::ItemImageInfo;

use super::{ArtworkCache, FetcherPolicy, ImageFetch, LibraryScanner, ResolverGuesses};
use crate::file_system::FerrofinFileSystem;
use crate::item_persistence_service::FerrofinItemPersistenceService;
use crate::virtual_folder_manager::FerrofinVirtualFolderManager;

/// TheTVDB with the series 5 and 6, each with a clear logo and a clear art,
/// and the images themselves.
struct Tvdb {
    base: String,
    /// The path of each request it had.
    requests: Arc<Mutex<Vec<String>>>,
    /// Whether `/artwork/types` answers something that cannot be read.
    types_unreadable: Arc<AtomicBool>,
}

impl Tvdb {
    fn start() -> Self {
        // Images are served on loopback, which downloads refuse by default.
        ferrofin_providers::destination::test_support::allow_loopback_images();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let types_unreadable = Arc::new(AtomicBool::new(false));
        let (log, unreadable) = (Arc::clone(&requests), Arc::clone(&types_unreadable));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let origin = base.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let target = request.split_whitespace().nth(1).unwrap_or_default();
                let path = target.split('?').next().unwrap_or_default().to_owned();
                let (status, body) = match path.as_str() {
                    "/login" => ("200 OK", r#"{"data":{"token":"tok"}}"#.to_owned()),
                    "/artwork/types" if unreadable.load(Ordering::SeqCst) => {
                        ("200 OK", "<html>".to_owned())
                    }
                    "/artwork/types" => (
                        "200 OK",
                        r#"{"data":[{"id":22,"name":"ClearArt","recordType":"series"},
                            {"id":23,"name":"ClearLogo","recordType":"series"}]}"#
                            .to_owned(),
                    ),
                    "/series/5/extended" | "/series/6/extended" => (
                        "200 OK",
                        format!(
                            r#"{{"data":{{"name":"Show","artworks":[
                                {{"type":22,"image":"{origin}/img/clearart.png"}},
                                {{"type":23,"image":"{origin}/img/clearlogo.png"}}],
                                "translations":{{"overviewTranslations":[
                                {{"language":"eng","overview":"From TheTVDB."}}]}}}}}}"#
                        ),
                    ),
                    image if image.starts_with("/img/") => ("200 OK", format!("GIF89a{image}")),
                    _ => ("404 Not Found", "{}".to_owned()),
                };
                let content_type = if path.starts_with("/img/") {
                    "image/png"
                } else {
                    "application/json"
                };
                log.lock().unwrap().push(path);
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            base,
            requests,
            types_unreadable,
        }
    }

    /// How often `path` was asked for.
    fn asked(&self, path: &str) -> usize {
        let requests = self.requests.lock().unwrap();
        requests.iter().filter(|asked| *asked == path).count()
    }

    /// A scanner that asks this TheTVDB, and writes artwork under `dir`.
    async fn scanner(&self, dir: &std::path::Path) -> LibraryScanner {
        let db = Database::connect_in_memory().await.unwrap();
        db.run_migrations().await.unwrap();
        let vf = Arc::new(FerrofinVirtualFolderManager::new(dir.join("views")));
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db));
        LibraryScanner::new(vf, Arc::new(FerrofinFileSystem::new()), persistence)
            .with_metadata(
                Arc::new(ferrofin_providers::TmdbClient::new().with_base_url(&self.base)),
                dir.join("metadata"),
            )
            .with_tvdb(Arc::new(
                ferrofin_providers::TvdbClient::new().with_base_url(&self.base),
            ))
    }
}

fn series(id: &str) -> BaseItemEntity {
    BaseItemEntity {
        id: id.to_owned(),
        type_: "MediaBrowser.Controller.Entities.TV.Series".to_owned(),
        ..Default::default()
    }
}

/// Series 5 and 6 of the library, by their TheTVDB ids.
const FIVE: &str = "0f0f0f0f-0000-0000-0000-000000000005";
const SIX: &str = "0f0f0f0f-0000-0000-0000-000000000006";

/// The image pass of the series `id` with TheTVDB as the image fetcher, and
/// clear art, which a library takes none of by default, asked for.
async fn fetch_images(
    scanner: &LibraryScanner,
    cache: &mut ArtworkCache,
    id: &str,
) -> Vec<ItemImageInfo> {
    let options = LibraryOptions {
        type_options: vec![TypeOptions {
            type_: Some("Series".to_owned()),
            image_fetchers: vec!["TheTVDB".to_owned()],
            image_options: vec![ImageOption {
                type_: ImageType::Art,
                limit: 1,
                min_width: 0,
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let policy = FetcherPolicy {
        options: Some(&options),
        ..Default::default()
    };
    scanner
        .fetch_remote_images(&series(id), cache, policy, ImageFetch::MissingOnly, &[])
        .await
}

/// The bytes saved as the image of type `kind`.
fn saved(images: &[ItemImageInfo], kind: ImageType) -> String {
    let image = images.iter().find(|image| image.image_type == kind);
    std::fs::read_to_string(&image.expect("an image of the type").path).unwrap()
}

/// The clear logo is saved as the Logo and the clear art as the Art, and two
/// series read the list of types once.
#[tokio::test]
async fn a_scan_saves_a_clear_logo_as_logo_and_a_clear_art_as_art() {
    let tvdb = Tvdb::start();
    let tmp = tempfile::tempdir().unwrap();
    let scanner = tvdb.scanner(tmp.path()).await;
    let mut cache = ArtworkCache::default();
    for (id, tvdb_id) in [(FIVE, "5"), (SIX, "6")] {
        cache
            .item_provider_ids
            .insert(id.to_owned(), vec![("Tvdb".to_owned(), tvdb_id.to_owned())]);
        let images = fetch_images(&scanner, &mut cache, id).await;
        assert_eq!(saved(&images, ImageType::Logo), "GIF89a/img/clearlogo.png");
        assert_eq!(saved(&images, ImageType::Art), "GIF89a/img/clearart.png");
    }
    assert_eq!(tvdb.asked("/artwork/types"), 1);
}

/// A list of types that cannot be read leaves the series its TheTVDB
/// metadata, counts as the image pass's failure (so the refresh is not
/// recorded as complete) and is not remembered: the next pass reads the list
/// again and takes the artwork from the record it still has.
#[tokio::test]
async fn an_unreadable_type_list_costs_one_refresh_its_artwork_only() {
    let tvdb = Tvdb::start();
    let tmp = tempfile::tempdir().unwrap();
    let scanner = tvdb.scanner(tmp.path()).await;
    let mut cache = ArtworkCache::default();
    tvdb.types_unreadable.store(true, Ordering::SeqCst);

    let ids = [("Tvdb".to_owned(), "5".to_owned())];
    let guesses = ResolverGuesses {
        own_language: Some("en".to_owned()),
        ..Default::default()
    };
    let row = series(FIVE);
    let metadata = scanner.fetch_tvdb_metadata(&row, "Series", &mut cache, &ids, &guesses);
    let (answer, failures) = count_request_failures(Box::pin(metadata)).await;
    assert_eq!(
        answer.expect("the metadata").item.overview.as_deref(),
        Some("From TheTVDB.")
    );
    assert_eq!(failures, 0);

    let images = fetch_images(&scanner, &mut cache, FIVE);
    let (images, failures) = count_request_failures(Box::pin(images)).await;
    assert!(images.is_empty(), "{images:?}");
    assert_eq!(failures, 1);

    tvdb.types_unreadable.store(false, Ordering::SeqCst);
    let images = fetch_images(&scanner, &mut cache, FIVE).await;
    assert_eq!(saved(&images, ImageType::Logo), "GIF89a/img/clearlogo.png");
    assert_eq!(tvdb.asked("/series/5/extended"), 1);
}
