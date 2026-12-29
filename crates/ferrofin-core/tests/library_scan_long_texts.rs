//! A text too long for PostgreSQL's indexes costs a scan that text and nothing else.
//! SQLite stores it.

use std::path::Path;
use std::sync::Arc;

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::ItemTypeLookup;
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinPeopleRepository,
    FerrofinVirtualFolderManager, LibraryScanner,
};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql::{self, Backend};
use ferrofin_db::test_support::{incompressible, test_db};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::options::InternalPeopleQuery;
use ferrofin_traits::persistence::{ItemPersistenceService as _, PeopleRepository};
use uuid::Uuid;

/// What a film kept: its title, genres, studios, tags, cast with roles, and ids.
type Kept = [String; 6];

type Scanned = (
    LibraryScanner,
    Arc<FerrofinItemPersistenceService>,
    Arc<FerrofinPeopleRepository>,
);

/// A scanner over one library of `path`.
async fn library(db: &Database, root: &Path, kind: CollectionTypeOptions, path: &Path) -> Scanned {
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let people = Arc::new(FerrofinPeopleRepository::new(db.clone()));
    let folders: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(root.join("views")).with_item_store(persistence.clone()),
    );
    folders
        .add_virtual_folder(
            "Library",
            Some(kind),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: path.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("a library");
    let scanner = LibraryScanner::new(
        folders,
        Arc::new(FerrofinFileSystem::new()),
        persistence.clone(),
    )
    .with_items(Arc::new(FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ItemTypeLookup::new()),
    )))
    .with_people(people.clone());

    (scanner, persistence, people)
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // the films with what is kept of each, then two scans
async fn a_text_too_long_for_an_index_costs_only_itself() {
    let db = test_db().await;
    let long = incompressible(5_000);
    let tmp = tempfile::tempdir().expect("a directory");
    let films = tmp.path().join("films");
    let genre = "<genre>Drama</genre>";
    let ann = "<actor><name>Ann</name><role>Self</role></actor>";
    // Each film's NFO, and what is kept of it with the long text and without.
    let kept = |long: bool, with: [&str; 6], without: [&str; 6]| -> Kept {
        (if long { with } else { without }).map(str::to_owned)
    };
    let stored = db.backend() == Backend::Sqlite;
    let cases: [(&str, String, Kept); 7] = [
        (
            "Title",
            format!("<title>{long}</title>{genre}"),
            kept(
                stored,
                [&long, "Drama", "", "", "", ""],
                ["Title", "Drama", "", "", "", ""],
            ),
        ),
        (
            "Genre",
            format!("{genre}<genre>{long}</genre><tag>calm</tag>"),
            kept(
                stored,
                ["Genre", &format!("Drama|{long}"), "", "calm", "", ""],
                ["Genre", "Drama", "", "calm", "", ""],
            ),
        ),
        (
            "Studio",
            format!("{genre}<studio>{long}</studio><studio>Acme</studio>"),
            kept(
                stored,
                ["Studio", "Drama", &format!("{long}|Acme"), "", "", ""],
                ["Studio", "Drama", "Acme", "", "", ""],
            ),
        ),
        (
            "Tag",
            format!("{genre}<tag>calm</tag><tag>{long}</tag>"),
            kept(
                stored,
                ["Tag", "Drama", "", &format!("calm|{long}"), "", ""],
                ["Tag", "Drama", "", "calm", "", ""],
            ),
        ),
        (
            "Person",
            format!("{genre}{ann}<actor><name>{long}</name></actor>"),
            kept(
                stored,
                [
                    "Person",
                    "Drama",
                    "",
                    "",
                    &format!("Ann as Self|{long} as "),
                    "",
                ],
                ["Person", "Drama", "", "", "Ann as Self", ""],
            ),
        ),
        (
            "Role",
            format!("{genre}{ann}<actor><name>Bob</name><role>{long}</role></actor>"),
            kept(
                stored,
                [
                    "Role",
                    "Drama",
                    "",
                    "",
                    &format!("Ann as Self|Bob as {long}"),
                    "",
                ],
                ["Role", "Drama", "", "", "Ann as Self|Bob as ", ""],
            ),
        ),
        (
            "Id",
            format!(
                r#"{genre}<uniqueid type="Other">{long}</uniqueid><uniqueid type="Tmdb">603</uniqueid>"#
            ),
            kept(
                stored,
                ["Id", "Drama", "", "", "", &format!("Other={long}|Tmdb=603")],
                ["Id", "Drama", "", "", "", "Tmdb=603"],
            ),
        ),
    ];
    for (name, nfo, _) in &cases {
        let folder = films.join(name);
        std::fs::create_dir_all(&folder).expect("a directory");
        std::fs::write(folder.join(format!("{name}.mkv")), "").expect("a film");
        let title = if *name == "Title" {
            String::new()
        } else {
            format!("<title>{name}</title>")
        };
        std::fs::write(
            folder.join(format!("{name}.nfo")),
            format!("<movie>{title}{nfo}</movie>"),
        )
        .expect("an NFO");
    }

    let (scanner, persistence, people) =
        library(&db, tmp.path(), CollectionTypeOptions::movies, &films).await;
    for scan in ["first", "second"] {
        let outcome = scanner.scan_all().await.expect(scan);
        assert_eq!(outcome.skipped, 0, "the {scan} scan");
        // No provider runs here, so no film counts as refreshed: the second scan reads and
        // saves each one again.
        let saved = outcome.created + outcome.updated;
        assert_eq!(saved, cases.len(), "the {scan} scan saves every film");
        for (name, _, expected) in &cases {
            let path = films.join(name).join(format!("{name}.mkv"));
            let film: BaseItemEntity =
                sql::query_as(r#"SELECT * FROM "BaseItems" WHERE "Path" = ?1"#)
                    .bind(path.to_string_lossy().into_owned())
                    .fetch_one(db.pool())
                    .await
                    .unwrap_or_else(|err| panic!("{name} after the {scan} scan: {err}"));
            let id = Uuid::parse_str(&film.id).expect("an id");
            let cast = people
                .get_people(&InternalPeopleQuery {
                    item_id: id,
                    ..InternalPeopleQuery::default()
                })
                .await
                .expect("the cast")
                .items;
            let cast: Vec<String> = cast
                .into_iter()
                .map(|person| format!("{} as {}", person.name, person.role.unwrap_or_default()))
                .collect();
            let mut ids: Vec<String> = persistence
                .provider_ids_for_items(&[id])
                .await
                .expect("the ids")
                .into_values()
                .flatten()
                .map(|(provider, id)| format!("{provider}={id}"))
                .collect();
            ids.sort_unstable();
            let found: Kept = [
                film.name.unwrap_or_default(),
                film.genres.unwrap_or_default(),
                film.studios.unwrap_or_default(),
                film.tags.unwrap_or_default(),
                cast.join("|"),
                ids.join("|"),
            ];
            assert_eq!(&found, expected, "{name} after the {scan} scan");
        }
    }
}

/// A series' provider id, else its name, is part of the key its seasons and episodes are
/// stored with, which one entry of a season holds twice. An id too long for any entry is
/// left out, so the name serves; with one too long for that entry alone, the series' own
/// id is the key.
#[rstest::rstest]
#[case::for_any_entry(incompressible(5_000), "series-show-")]
#[case::for_a_season(incompressible(2_000), "")]
#[tokio::test]
async fn a_series_with_a_long_key_keeps_its_episodes(
    #[case] tvdb: String,
    #[case] key_on_postgres: &str,
) {
    let db = test_db().await;
    let tmp = tempfile::tempdir().expect("a directory");
    let shows = tmp.path().join("shows");
    let show = shows.join("Show");
    let episode = show.join("Season 01").join("Show S01E01.mkv");
    std::fs::create_dir_all(episode.parent().expect("a season")).expect("directories");
    std::fs::write(&episode, "").expect("an episode");
    let nfo =
        format!(r#"<tvshow><title>Show</title><uniqueid type="Tvdb">{tvdb}</uniqueid></tvshow>"#);
    std::fs::write(show.join("tvshow.nfo"), nfo).expect("an NFO");
    let (scanner, ..) = library(&db, tmp.path(), CollectionTypeOptions::tvshows, &shows).await;

    for scan in ["first", "second"] {
        let outcome = scanner.scan_all().await.expect(scan);
        assert_eq!(outcome.skipped, 0, "the {scan} scan");
        let stored = async |column: &str, path: &Path| -> String {
            sql::query_scalar(sql::AssertSqlSafe(format!(
                r#"SELECT "{column}" FROM "BaseItems" WHERE "Path" = ?1"#
            )))
            .bind(path.to_string_lossy().into_owned())
            .fetch_one(db.pool())
            .await
            .unwrap_or_else(|err| panic!("{column} of {path:?} after the {scan} scan: {err}"))
        };
        let own_id = Uuid::parse_str(&stored("Id", &show).await).expect("an id");
        let key = stored("PresentationUniqueKey", &show).await;
        match db.backend() {
            Backend::Sqlite => assert!(key.starts_with(&tvdb), "{key}"),
            Backend::Postgres if key_on_postgres.is_empty() => {
                assert_eq!(key, own_id.as_simple().to_string());
            }
            Backend::Postgres => assert!(key.starts_with(key_on_postgres), "{key}"),
        }
        assert_eq!(
            stored("SeriesPresentationUniqueKey", &episode).await,
            key,
            "the episode's after the {scan} scan"
        );
    }
}
