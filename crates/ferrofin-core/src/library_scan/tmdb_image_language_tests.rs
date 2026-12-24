//! What a scan asks TheMovieDb for, and which of its images it takes, under
//! each kind of metadata language (gl-2141).

use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};

use ferrofin_db::Database;
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_traits::library::VirtualFolderManager;

use super::LibraryScanner;
use crate::file_system::FerrofinFileSystem;
use crate::item_persistence_service::FerrofinItemPersistenceService;
use crate::virtual_folder_manager::FerrofinVirtualFolderManager;

/// The images a fake item has, best rated first: an English one, then one
/// per region.
const IMAGES: [(&str, &str); 7] = [
    ("en", "US"),
    ("es", "ES"),
    ("es", "AR"),
    ("de", "DE"),
    ("pt", "PT"),
    ("zh", "CN"),
    ("xx", ""),
];

/// A fake TheMovieDb (API and image host) with one movie (603) and one
/// one-episode series (1399). It logs every request's path and query.
fn spawn_tmdb() -> (String, Arc<Mutex<Vec<String>>>) {
    // Images are served on loopback, which downloads refuse by default.
    ferrofin_providers::destination::test_support::allow_loopback_images();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server_log = Arc::clone(&log);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let target = request.split_whitespace().nth(1).unwrap_or_default();
            server_log.lock().expect("log").push(target.to_owned());
            let path = target.split('?').next().unwrap_or_default();
            let (content_type, body) = if path.starts_with("/img/") {
                ("image/png", "GIF89aimage".to_owned())
            } else if let Some(item) = path.strip_suffix("/images") {
                let images: Vec<_> = IMAGES
                    .iter()
                    .zip(1..)
                    .map(|((language, region), place)| {
                        serde_json::json!({
                            "file_path": format!("{item}-{language}-{region}.png"),
                            "iso_639_1": language,
                            "iso_3166_1": region,
                            "width": 1920,
                            "vote_average": 10 - place,
                        })
                    })
                    .collect();
                (
                    "application/json",
                    serde_json::json!({"posters": images, "stills": []}).to_string(),
                )
            } else {
                (
                    "application/json",
                    match path {
                        "/search/movie" => r#"{"results": [{"id": 603, "title": "Film"}]}"#,
                        "/search/tv" => r#"{"results": [{"id": 1399, "name": "Show"}]}"#,
                        "/movie/603" => r#"{"id": 603, "title": "Film"}"#,
                        "/tv/1399" => r#"{"id": 1399, "name": "Show"}"#,
                        "/tv/1399/season/1" => {
                            r#"{"name": "Season 1", "episodes": [
                                {"id": 1, "episode_number": 1, "name": "One"}]}"#
                        }
                        _ => "{}",
                    }
                    .to_owned(),
                )
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (format!("http://{addr}"), log)
}

/// Scans a new movie, series, season and episode on a server set to
/// `language` and `country`, and returns the requests TheMovieDb got.
async fn first_scan(language: &str, country: &str) -> Vec<reqwest::Url> {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (movies, tv) = (tmp.path().join("movies"), tmp.path().join("tv"));
    std::fs::create_dir_all(movies.join("Film")).expect("movie dir");
    std::fs::write(movies.join("Film/Film.mkv"), b"").expect("movie");
    std::fs::create_dir_all(tv.join("Show/Season 01")).expect("season dir");
    std::fs::write(tv.join("Show/Season 01/Show S01E01.mkv"), b"").expect("episode");
    let (base, log) = spawn_tmdb();

    let db = Database::connect_in_memory().await.expect("db");
    db.run_migrations().await.expect("migrations");
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db));
    let vf: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(tmp.path().join("default"))
            .with_item_store(persistence.clone()),
    );
    for (name, kind, path) in [
        ("Movies", CollectionTypeOptions::movies, movies),
        ("TV", CollectionTypeOptions::tvshows, tv),
    ] {
        vf.add_virtual_folder(
            name,
            Some(kind),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: path.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("library");
    }
    let tmdb = ferrofin_providers::TmdbClient::new()
        .with_base_url(&base)
        .with_image_root(&format!("{base}/img"));
    let locale = (language.to_owned(), country.to_owned());
    LibraryScanner::new(vf, Arc::new(FerrofinFileSystem::new()), persistence)
        .with_metadata(Arc::new(tmdb), tmp.path().join("metadata"))
        .with_metadata_locale(move || locale.clone())
        .scan(None)
        .await
        .expect("scan");
    let log = log.lock().expect("log").clone();
    log.iter()
        .map(|target| reqwest::Url::parse(&format!("{base}{target}")).expect("url"))
        .collect()
}

/// The metadata requests of every kind name the image languages
/// `GetImageLanguagesParam(MetadataLanguage, MetadataCountryCode)` gives, and
/// the image pass, which asks for every language, takes the best image in the
/// library's own language, else the English one (`GetImageLanguage`, then
/// `OrderByLanguageDescending`, both by `GetPreferredMetadataLanguage`).
#[rstest::rstest]
#[case::latin_america_in_mexico("es-419", "MX", "es-MX,null,en", "es-AR")]
#[case::latin_america_in_argentina("es-419", "AR", "es-AR,null,en", "es-AR")]
#[case::latin_america_in_spain("es-419", "ES", "es-MX,null,en", "es-AR")]
#[case::latin_america_with_no_country("es-419", "", "es,null,en", "es-AR")]
#[case::spanish("es", "ES", "es,null,en", "es-ES")]
#[case::swiss_german("de-CH", "CH", "de,null,en", "de-DE")]
#[case::brazil("pt-BR", "BR", "pt-BR,null,en", "en-US")]
#[case::taiwan("zh-TW", "TW", "zh-TW,null,en", "en-US")]
#[case::simplified_chinese("zh-hans", "CN", "zh-HANS,null,en", "en-US")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_asks_for_and_takes_images_in_the_library_language(
    #[case] language: &str,
    #[case] country: &str,
    #[case] image_languages: &str,
    #[case] image: &str,
) {
    let requests = first_scan(language, country).await;
    for item in [
        "/movie/603",
        "/tv/1399",
        "/tv/1399/season/1",
        "/tv/1399/season/1/episode/1",
    ] {
        let asked: Vec<_> = requests
            .iter()
            .filter(|url| url.path() == item)
            .map(|url| {
                url.query_pairs()
                    .find(|(key, _)| key == "include_image_language")
                    .map(|(_, value)| value.into_owned())
            })
            .collect();
        assert_eq!(asked, [Some(image_languages.to_owned())], "{item}");
        let taken: Vec<_> = requests
            .iter()
            .filter_map(|url| url.path().strip_prefix("/img/original"))
            .filter_map(|path| path.strip_prefix(item)?.strip_prefix('-'))
            .collect();
        assert_eq!(taken, [format!("{image}.png")], "{item}");
    }
}
