//! A WASM plugin's metadata source runs at its configured rank among a
//! library's remote providers, end to end: a real `ferrofin:plugin`
//! component (an **inline WAT fixture**, compiled at test time — no `.wasm`
//! in the repo) loaded by the plugin host, its `metadata-lookup` export
//! folded by a real library scan with TheMovieDb, exactly as upstream's
//! `MetadataService.ExecuteRemoteProviders` folds every remote provider in
//! `ProviderManager.GetMetadataProvidersInternal`'s order (the library's
//! `MetadataFetcherOrder`, then `IHasOrder`, which a WASM plugin cannot
//! declare: upstream's 50).
//!
//! The plugin (`WatDb`, a named provider for movies) answers every movie
//! with an overview, a community rating, a tagline and its own id; the
//! TheMovieDb stand-in answers The Matrix with an overview, a rating and a
//! release date, but no tagline. So which provider won a field both answer
//! is visible on the saved row, and so is a gap only the plugin fills.
//!
//! A second form of the plugin also answers with a title, dates and a cast,
//! and tells back what it was asked: the language, the country, the item's
//! numbers and its series' ids.
//!
//! An item with no file of its own (a box set) is refreshed by the provider
//! manager instead of the scan, which asks the same component.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, stored_type_name};
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinPeopleRepository,
    FerrofinVirtualFolderManager, LibraryScanner, ScanCancel, ScanPasses, ScanRun,
};
use ferrofin_db::entities::base_items::{BaseItemEntity, PeopleEntity};
use ferrofin_db::sql;
use ferrofin_db::test_support::test_db;
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo, TypeOptions};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{CollectionTypeOptions, MetadataField};
use ferrofin_providers::library_options::fetcher_names::TMDB;
use ferrofin_providers::{LocalProviderManager, TmdbClient};
use ferrofin_traits::library::{ScanTarget, VirtualFolderManager};
use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRepository, PeopleRepository};
use ferrofin_traits::providers::{
    MetadataRefreshMode, MetadataRefreshOptions, ProviderManager as _,
};
use ferrofin_wasm::{WasmPluginHost, WasmSettings};
use uuid::Uuid;

mod common;

use common::{
    EnabledStub, FIXTURE_ACTOR, FIXTURE_ACTOR_ID, FIXTURE_OVERVIEW, FIXTURE_PREMIERE,
    FIXTURE_RATING, FIXTURE_ROLE, FIXTURE_TAGLINE, FIXTURE_TITLE, LookupAnswer,
    metadata_provider_fixture,
};

/// The plugin's advertised provider name — what the library-options fetcher
/// lists show and `MetadataFetcherOrder` stores.
const WATDB: &str = "WatDb";

/// TheMovieDb's overview of The Matrix.
const TMDB_OVERVIEW: &str = "About The Matrix.";

/// TheMovieDb's community rating of The Matrix.
const TMDB_RATING: f64 = 8.0;

/// A TheMovieDb stand-in for one movie (The Matrix → 603) that can be
/// switched to answer "nothing here" (a 404: a miss, not a failure).
struct Tmdb {
    base: String,
    misses: Arc<AtomicBool>,
}

impl Tmdb {
    fn spawn() -> Self {
        let misses = Arc::new(AtomicBool::new(false));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let missing = Arc::clone(&misses);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = request.lines().next().unwrap_or_default().to_owned();
                let body = if missing.load(Ordering::SeqCst) {
                    None
                } else if line.contains("/search/movie") {
                    Some(r#"{"results": [{"id": 603, "title": "The Matrix"}]}"#.to_owned())
                } else if line.contains("/movie/603?") {
                    // A trailer, so no backfill asks again on its own.
                    Some(format!(
                        r#"{{"id": 603, "title": "The Matrix", "overview": "{TMDB_OVERVIEW}",
                            "vote_average": {TMDB_RATING}, "release_date": "1999-03-30",
                            "credits": {{"cast": [{{"id": 6384, "name": "Keanu Reeves",
                                "character": "Neo", "order": 0}}]}},
                            "videos": {{"results": [{{"site": "YouTube", "type": "Trailer",
                                "key": "k", "name": "Trailer"}}]}}}}"#
                    ))
                } else {
                    None
                };
                let (status, payload) =
                    body.map_or_else(|| ("404 Not Found", "{}".to_owned()), |b| ("200 OK", b));
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            }
        });
        Self {
            base: format!("http://{addr}"),
            misses,
        }
    }

    /// From now on, TheMovieDb has nothing for anything.
    fn miss_everything(&self) {
        self.misses.store(true, Ordering::SeqCst);
    }
}

/// Writes the `WatDb` plugin for `kind` into `plugins` and loads it.
async fn load_watdb(plugins: &Path, kind: &str, answer: LookupAnswer) -> WasmPluginHost {
    std::fs::create_dir_all(plugins).expect("plugins dir");
    let wat =
        metadata_provider_fixture("77777777-7777-7777-7777-777777777777", WATDB, kind, answer);
    let component = wat::parse_str(&wat).expect("the fixture WAT compiles");
    std::fs::write(plugins.join("watdb.wasm"), component).expect("write the component");
    load_host(plugins).await
}

/// Loads the one-plugin directory `plugins` and arms the host, as the
/// composition root does once the server's managers exist (an unarmed host's
/// sources are inert). Every plugin is enabled.
async fn load_host(plugins: &Path) -> WasmPluginHost {
    let dir = plugins.to_path_buf();
    let host =
        tokio::task::spawn_blocking(move || WasmPluginHost::load(&dir, &WasmSettings::default()))
            .await
            .expect("load task")
            .expect("load the plugins");
    assert_eq!(host.plugins().len(), 1, "the fixture plugin loads");
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        lyrics: Arc::new(common::StubLyrics::default()),
        subtitles: Arc::new(common::StubSubtitles::default()),
        collections: Arc::new(common::StubCollections::default()),
        media_streams: Arc::new(common::StubStreams),
        extractor: Arc::new(common::StubExtractor::default()),
        analysis: Arc::new(tokio::sync::Semaphore::new(1)),
        users: Arc::new(common::StubUsers),
        user_data: Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: Arc::new(common::StubTv),
        handle: tokio::runtime::Handle::current(),
        library: Arc::new(common::OneMovieLibrary {
            seen: std::sync::Mutex::new(None),
        }),
        media_segments: Arc::new(common::RecordingSegments::default()),
        plugins: Arc::new(EnabledStub(b"{}".to_vec())),
        ..common::armed(tokio::runtime::Handle::current())
    });
    host
}

/// The movie of a [`Library::new`], below the library's folder.
const MOVIE: &str = "The Matrix (1999)/The Matrix (1999).mkv";

/// A library scanned with TheMovieDb and the WASM plugin answering `answer`,
/// on a server whose metadata language is French and whose country is Canada.
struct Library {
    tmp: tempfile::TempDir,
    _host: WasmPluginHost,
    tmdb: Tmdb,
    scanner: LibraryScanner,
    persistence: Arc<FerrofinItemPersistenceService>,
    people: Arc<dyn PeopleRepository>,
    db: ferrofin_db::Database,
}

impl Library {
    /// A movie library holding [`MOVIE`] (and, with `nfo`, a `movie.nfo`
    /// naming only its title).
    async fn new(options: LibraryOptions, answer: LookupAnswer, nfo: bool) -> Self {
        let mut files = vec![(MOVIE, "0123456789")];
        if nfo {
            files.push((
                "The Matrix (1999)/movie.nfo",
                "<movie><title>The Matrix</title></movie>",
            ));
        }
        Self::holding(CollectionTypeOptions::movies, &files, options, answer).await
    }

    /// A library of `collection` holding `files`: paths and what is in them.
    async fn holding(
        collection: CollectionTypeOptions,
        files: &[(&str, &str)],
        options: LibraryOptions,
        answer: LookupAnswer,
    ) -> Self {
        let tmp = tempfile::tempdir().expect("tmp");
        let host = load_watdb(&tmp.path().join("plugins"), "Movie", answer).await;

        let media = tmp.path().join("media");
        for (path, content) in files {
            let path = media.join(path);
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("mkdir");
            std::fs::write(path, content).expect("write the file");
        }
        let db = test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("views"))
                .with_item_store(persistence.clone()),
        );
        vf.add_virtual_folder(
            "Library",
            Some(collection),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: media.to_string_lossy().into_owned(),
                }],
                ..options
            },
        )
        .await
        .expect("add the library");
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        let people: Arc<dyn PeopleRepository> = Arc::new(FerrofinPeopleRepository::new(db.clone()));
        let tmdb = Tmdb::spawn();
        let scanner =
            LibraryScanner::new(vf, Arc::new(FerrofinFileSystem::new()), persistence.clone())
                .with_items(items)
                .with_metadata(
                    Arc::new(TmdbClient::new().with_base_url(&tmdb.base)),
                    tmp.path().join("metadata"),
                )
                .with_people(Arc::clone(&people))
                .with_metadata_locale(|| ("fr".to_owned(), "CA".to_owned()))
                .with_dynamic_providers(host.metadata_providers())
                .with_progress_every(0);
        Self {
            tmp,
            _host: host,
            tmdb,
            scanner,
            persistence,
            people,
            db,
        }
    }

    /// `POST /Items/{id}/Refresh` on the item at `path`, below the library's
    /// folder: that item alone, by one of the dashboard's choices.
    async fn refresh(&self, path: &str, choice: &str) {
        self.refresh_with(path, &dashboard(choice)).await;
    }

    async fn refresh_with(&self, path: &str, options: &MetadataRefreshOptions) {
        let path = self.tmp.path().join("media").join(path);
        let none = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::None,
            image_refresh_mode: MetadataRefreshMode::None,
            ..MetadataRefreshOptions::default()
        };
        self.scanner
            .scan_target(
                &ScanTarget::Items(vec![path.to_string_lossy().into_owned()]),
                ScanRun::new(options, &none, &ScanCancel::new()).with_passes(ScanPasses::Touched),
            )
            .await
            .expect("refresh");
    }

    /// The library's one item of `kind`.
    async fn row(&self, kind: BaseItemKind) -> BaseItemEntity {
        sql::query_as(r#"SELECT * FROM "BaseItems" WHERE "Type" = ?1"#)
            .bind(stored_type_name(kind).expect("a stored kind"))
            .fetch_one(self.db.pool())
            .await
            .expect("one item of the kind")
    }

    async fn movie_row(&self) -> BaseItemEntity {
        self.row(BaseItemKind::Movie).await
    }

    /// The external ids of the library's one item of `kind`, by provider.
    async fn ids(&self, kind: BaseItemKind) -> Vec<(String, String)> {
        let id = Uuid::parse_str(&self.row(kind).await.id).expect("id");
        self.ids_of(id).await
    }

    async fn ids_of(&self, id: Uuid) -> Vec<(String, String)> {
        let mut ids = self
            .persistence
            .provider_ids_for_items(&[id])
            .await
            .expect("ids")
            .remove(&id)
            .unwrap_or_default();
        ids.sort();
        ids
    }

    async fn movie_ids(&self) -> Vec<(String, String)> {
        self.ids(BaseItemKind::Movie).await
    }

    /// Who `item` credits: name, kind and role.
    async fn cast(&self, item: &BaseItemEntity) -> Vec<(String, String, String)> {
        let id = Uuid::parse_str(&item.id).expect("id");
        let mut credits = self.people.get_people_batch(&[id]).await.expect("people");
        credits
            .remove(&id)
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                (
                    p.name,
                    p.person_type.unwrap_or_default(),
                    p.role.unwrap_or_default(),
                )
            })
            .collect()
    }

    /// Checks everything a [`LookupAnswer::Credits`] says of an item, whatever
    /// its kind, asked in `language` and `country`.
    async fn has_the_plugins_credits(&self, item: &BaseItemEntity, language: &str, country: &str) {
        let what = &item.type_;
        assert_eq!(item.name.as_deref(), Some(FIXTURE_TITLE), "{what}");
        assert_eq!(item.original_title.as_deref(), Some(language), "{what}");
        assert_eq!(item.forced_sort_name.as_deref(), Some(country), "{what}");
        assert_eq!(
            item.premiere_date.map(|date| date.to_rfc3339()),
            Some(format!("{FIXTURE_PREMIERE}T00:00:00+00:00")),
            "{what}"
        );
        assert_eq!(self.cast(item).await, [plugin_credit()], "{what}");
        let actor = self
            .people
            .find_person_item_ids(&[FIXTURE_ACTOR.to_owned()])
            .await
            .expect("people");
        let actor = actor[0].expect("the actor's own item");
        assert_eq!(
            self.ids_of(actor).await,
            [("Tmdb".to_owned(), FIXTURE_ACTOR_ID.to_owned())],
            "{what}"
        );
    }
}

fn plugin_credit() -> (String, String, String) {
    (
        FIXTURE_ACTOR.to_owned(),
        "Actor".to_owned(),
        FIXTURE_ROLE.to_owned(),
    )
}

/// A library whose admin ticked TheMovieDb and the plugin for movies and
/// saved `order` as their order.
fn movie_order(order: &[&str]) -> LibraryOptions {
    LibraryOptions {
        type_options: vec![TypeOptions {
            type_: Some("Movie".to_owned()),
            metadata_fetchers: vec![TMDB.to_owned(), WATDB.to_owned()],
            metadata_fetcher_order: order.iter().map(|n| (*n).to_owned()).collect(),
            ..TypeOptions::default()
        }],
        ..LibraryOptions::default()
    }
}

/// The dashboard's three refresh choices.
fn dashboard(choice: &str) -> MetadataRefreshOptions {
    use MetadataRefreshMode::{Default, FullRefresh};
    match choice {
        "scan" => MetadataRefreshOptions::for_item_refresh(Default, Default, false, false, false),
        "missing" => {
            MetadataRefreshOptions::for_item_refresh(FullRefresh, FullRefresh, false, false, false)
        }
        "replace" => {
            MetadataRefreshOptions::for_item_refresh(FullRefresh, FullRefresh, true, false, false)
        }
        other => panic!("no choice {other}"),
    }
}

/// Ranked before TheMovieDb, the plugin's answer wins every field it fills —
/// the overview and rating TheMovieDb answers too — and TheMovieDb, folded
/// after it, fills only what it left: the premiere date and year. Both
/// providers' ids are recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_wasm_source_ranked_before_tmdb_wins_a_field_tmdb_also_answers() {
    let library = Library::new(movie_order(&[WATDB, TMDB]), LookupAnswer::Metadata, false).await;
    library.scanner.scan_all().await.expect("scan");
    let movie = library.movie_row().await;
    assert_eq!(movie.overview.as_deref(), Some(FIXTURE_OVERVIEW));
    assert_eq!(movie.community_rating, Some(FIXTURE_RATING));
    assert_eq!(movie.tagline.as_deref(), Some(FIXTURE_TAGLINE));
    assert_eq!(
        movie.production_year,
        Some(1999),
        "TheMovieDb fills the year"
    );
    assert!(
        movie.date_last_refreshed.is_some(),
        "both answered: the refresh is complete"
    );
    assert_eq!(
        library.movie_ids().await,
        [
            ("Tmdb".to_owned(), "603".to_owned()),
            ("WatDb".to_owned(), "w1".to_owned())
        ]
    );
}

/// Ranked after TheMovieDb, the plugin only fills what TheMovieDb left: its
/// tagline lands, TheMovieDb's overview and rating stand.
#[tokio::test(flavor = "multi_thread")]
async fn a_wasm_source_ranked_after_tmdb_only_fills_the_gaps() {
    let library = Library::new(movie_order(&[TMDB, WATDB]), LookupAnswer::Metadata, false).await;
    library.scanner.scan_all().await.expect("scan");
    let movie = library.movie_row().await;
    assert_eq!(movie.overview.as_deref(), Some(TMDB_OVERVIEW));
    assert_eq!(movie.community_rating, Some(TMDB_RATING));
    assert_eq!(movie.tagline.as_deref(), Some(FIXTURE_TAGLINE));
    assert!(
        library
            .movie_ids()
            .await
            .contains(&("WatDb".to_owned(), "w1".to_owned())),
        "a provider ranked after still records its own id"
    );
}

/// A plugin the saved order leaves out — a library that never saved movie
/// options, one whose order is empty, or one ranking only TheMovieDb — ranks
/// by its `IHasOrder`, upstream's 50 for a provider that declares none
/// (`GetDefaultOrder`), so TheMovieDb (`IHasOrder` 1) runs before it and it
/// fills only what TheMovieDb left.
#[rstest::rstest]
#[case::no_saved_options(LibraryOptions::default())]
#[case::empty_order(movie_order(&[]))]
#[case::only_tmdb_ranked(movie_order(&[TMDB]))]
#[tokio::test(flavor = "multi_thread")]
async fn an_unranked_wasm_source_takes_the_default_order(#[case] options: LibraryOptions) {
    let library = Library::new(options, LookupAnswer::Metadata, false).await;
    library.scanner.scan_all().await.expect("scan");
    let movie = library.movie_row().await;
    assert_eq!(movie.overview.as_deref(), Some(TMDB_OVERVIEW));
    assert_eq!(movie.community_rating, Some(TMDB_RATING));
    assert_eq!(movie.tagline.as_deref(), Some(FIXTURE_TAGLINE));
}

/// A plugin whose `metadata-lookup` errors is a provider that FAILED, like a
/// built-in one whose request fails (`ExecuteRemoteProviders` counts it,
/// `MetadataService.cs:1015-1022`): ranked first, it keeps a scan in which
/// TheMovieDb answered from being recorded as a completed refresh, so every
/// later scan asks again. And it clears nothing: once TheMovieDb has nothing
/// either, a refresh in any mode keeps the stored overview and rating —
/// "Replace all metadata" included, which erases old values only when a
/// remote provider answered with something to replace them
/// (`MetadataService.cs:899-906`; the movie's NFO is what this pass read).
#[rstest::rstest]
#[case::scan("scan")]
#[case::search_missing("missing")]
#[case::replace_all("replace")]
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_wasm_source_is_a_failure_that_clears_nothing(#[case] choice: &str) {
    let library = Library::new(movie_order(&[WATDB, TMDB]), LookupAnswer::Down, true).await;
    library.scanner.scan_all().await.expect("scan");
    let movie = library.movie_row().await;
    assert_eq!(
        movie.overview.as_deref(),
        Some(TMDB_OVERVIEW),
        "TheMovieDb still answers"
    );
    assert_eq!(movie.community_rating, Some(TMDB_RATING));
    assert!(
        movie.date_last_refreshed.is_none(),
        "the plugin's failure keeps the refresh from being stamped"
    );

    library.tmdb.miss_everything();
    library
        .scanner
        .scan_with(None, &dashboard(choice))
        .await
        .expect("rescan");
    let movie = library.movie_row().await;
    assert_eq!(
        movie.name.as_deref(),
        Some("The Matrix"),
        "the NFO was read"
    );
    assert_eq!(
        movie.overview.as_deref(),
        Some(TMDB_OVERVIEW),
        "{choice}: a failed provider erases nothing"
    );
    assert_eq!(movie.community_rating, Some(TMDB_RATING), "{choice}");
    assert!(
        movie.date_last_refreshed.is_none(),
        "{choice}: still unstamped, so the next scan asks again"
    );
}

/// A scan, then a refresh of the movie alone, store the title, original title,
/// sort title, premiere date and cast the plugin ranked first answers with, the
/// cast's ids on the people. It is asked in the library's language, and in the
/// server's country as the library names none.
#[tokio::test(flavor = "multi_thread")]
async fn a_wasm_source_supplies_titles_dates_and_cast() {
    let options = LibraryOptions {
        preferred_metadata_language: Some("de".to_owned()),
        ..movie_order(&[WATDB, TMDB])
    };
    let library = Library::new(options, LookupAnswer::Credits, false).await;
    library.scanner.scan_all().await.expect("scan");
    let movie = library.movie_row().await;
    library.has_the_plugins_credits(&movie, "de", "CA").await;
    assert_eq!(movie.overview.as_deref(), Some(FIXTURE_OVERVIEW));
    assert_eq!(movie.production_year, Some(1999), "a movie has no number");

    sql::query(
        r#"UPDATE "BaseItems" SET "Name" = 'x', "OriginalTitle" = 'x', "ForcedSortName" = 'x',
                  "PremiereDate" = NULL WHERE "Id" = ?1"#,
    )
    .bind(&movie.id)
    .execute(library.db.writer())
    .await
    .expect("other values");
    library.refresh(MOVIE, "replace").await;
    let movie = library.movie_row().await;
    library.has_the_plugins_credits(&movie, "de", "CA").await;
}

/// Picking the plugin's result in the Identify dialog refreshes the item with
/// that plugin asked first, by the id picked, though it ranks last.
#[tokio::test(flavor = "multi_thread")]
async fn a_picked_result_asks_its_plugin_first() {
    let library = Library::new(movie_order(&[TMDB, WATDB]), LookupAnswer::Metadata, false).await;
    library.scanner.scan_all().await.expect("scan");
    let movie = library.movie_row().await;
    assert_eq!(movie.overview.as_deref(), Some(TMDB_OVERVIEW));

    let picked = MetadataRefreshOptions {
        search_result: Some(ferrofin_model::providers::RemoteSearchResult {
            name: Some("The Matrix".to_owned()),
            production_year: Some(1999),
            provider_ids: Some([(WATDB.to_owned(), "w1".to_owned())].into_iter().collect()),
            search_provider_name: Some(WATDB.to_owned()),
            ..Default::default()
        }),
        ..dashboard("replace")
    };
    library.refresh_with(MOVIE, &picked).await;
    let movie = library.movie_row().await;
    assert_eq!(movie.overview.as_deref(), Some(FIXTURE_OVERVIEW));
    assert_eq!(movie.community_rating, Some(FIXTURE_RATING));
    assert!(
        library
            .movie_ids()
            .await
            .contains(&(WATDB.to_owned(), "w1".to_owned())),
        "{:?}",
        library.movie_ids().await
    );
}

/// Ranked after TheMovieDb, the plugin's title, date and cast change nothing
/// TheMovieDb answered: upstream merges the answers' people, and a merge adds
/// nobody (`MergePeople`). Its original title and sort title fill the gaps.
/// With no language or country of the library's own, it is asked in the
/// server's.
#[tokio::test(flavor = "multi_thread")]
async fn a_higher_ranked_providers_title_and_cast_stand() {
    let library = Library::new(movie_order(&[TMDB, WATDB]), LookupAnswer::Credits, false).await;
    library.scanner.scan_all().await.expect("scan");
    let movie = library.movie_row().await;
    assert_eq!(movie.name.as_deref(), Some("The Matrix"));
    assert_eq!(
        movie.premiere_date.map(|date| date.to_rfc3339()).as_deref(),
        Some("1999-03-30T00:00:00+00:00")
    );
    assert_eq!(
        library.cast(&movie).await,
        [(
            "Keanu Reeves".to_owned(),
            "Actor".to_owned(),
            "Neo".to_owned()
        )]
    );
    assert_eq!(movie.original_title.as_deref(), Some("fr"));
    assert_eq!(movie.forced_sort_name.as_deref(), Some("CA"));
}

/// A locked name and a locked cast stand whatever the plugin answers, on a
/// refresh that replaces everything else.
#[tokio::test(flavor = "multi_thread")]
async fn a_locked_name_and_cast_stand() {
    let library = Library::new(movie_order(&[WATDB]), LookupAnswer::Credits, false).await;
    library.scanner.scan_all().await.expect("scan");
    let movie = library.movie_row().await;
    let id = Uuid::parse_str(&movie.id).expect("id");
    sql::query(r#"UPDATE "BaseItems" SET "Name" = 'Mine', "OriginalTitle" = 'x' WHERE "Id" = ?1"#)
        .bind(&movie.id)
        .execute(library.db.writer())
        .await
        .expect("a name of the user's");
    let mine = PeopleEntity {
        id: ferrofin_db::store::guid_to_db(Uuid::new_v4()),
        name: "My Actor".to_owned(),
        person_type: Some("Actor".to_owned()),
        role: Some("Hero".to_owned()),
        primary_image_url: None,
        image_from_plugin: false,
        provider_ids: Vec::new(),
        sort_order: None,
    };
    library
        .people
        .update_people(id, &[mine])
        .await
        .expect("a cast of the user's");
    library
        .persistence
        .replace_locked_fields(
            id,
            &[MetadataField::Name, MetadataField::Cast].map(MetadataField::json_value),
        )
        .await
        .expect("lock");

    library.refresh(MOVIE, "replace").await;
    let movie = library.movie_row().await;
    assert_eq!(movie.name.as_deref(), Some("Mine"));
    assert_eq!(
        library.cast(&movie).await,
        [("My Actor".to_owned(), "Actor".to_owned(), "Hero".to_owned())]
    );
    assert_eq!(
        movie.original_title.as_deref(),
        Some("fr"),
        "the rest is replaced"
    );
}

/// A series, its season and an episode, by a scan and then each by a refresh
/// of its own: the plugin's title, date and cast are stored on all three. It
/// is told the season's number, both numbers of a file holding two episodes
/// and their season's, and the ids of the series the two belong to.
#[tokio::test(flavor = "multi_thread")]
async fn a_wasm_source_is_told_numbers_and_series_ids() {
    use BaseItemKind::{Episode, Season, Series};
    const SERIES: &str = "Show (2001) [tvdbid-121361]";
    let season = format!("{SERIES}/Season 01");
    let episode = format!("{season}/Show (2001) - S01E02-E03.mkv");
    let options = LibraryOptions {
        preferred_metadata_language: Some("de".to_owned()),
        metadata_country_code: Some("AT".to_owned()),
        type_options: ["Series", "Season", "Episode"]
            .map(|kind| TypeOptions {
                type_: Some(kind.to_owned()),
                metadata_fetchers: vec![WATDB.to_owned()],
                ..TypeOptions::default()
            })
            .to_vec(),
        ..LibraryOptions::default()
    };
    let library = Library::holding(
        CollectionTypeOptions::tvshows,
        &[(&episode, "0123456789")],
        options,
        LookupAnswer::Credits,
    )
    .await;
    library.scanner.scan_all().await.expect("scan");
    let series_ids = [("Tvdb".to_owned(), "121361".to_owned())];
    let check = async |kind, when: &str| {
        let row = library.row(kind).await;
        library.has_the_plugins_credits(&row, "de", "AT").await;
        assert_eq!(library.ids(kind).await, series_ids, "{when}: {kind:?}");
        let numbers = (row.production_year, row.community_rating, row.critic_rating);
        let expected = match kind {
            // The folder's year, which "Replace all metadata" clears when no
            // provider answers one (`MergeData`).
            Series => ((when == "scan").then_some(2001), None, None),
            Season => (Some(1), None, None),
            _ => (Some(2), Some(3.0), Some(1.0)),
        };
        assert_eq!(numbers, expected, "{when}: {kind:?}");
    };
    for kind in [Series, Season, Episode] {
        check(kind, "scan").await;
    }
    for (kind, path) in [(Episode, &*episode), (Season, &season), (Series, SERIES)] {
        sql::query(
            r#"UPDATE "BaseItems" SET "Name" = 'x', "OriginalTitle" = 'x', "ForcedSortName" = 'x',
                      "PremiereDate" = NULL WHERE "Type" = ?1"#,
        )
        .bind(stored_type_name(kind).expect("a stored kind"))
        .execute(library.db.writer())
        .await
        .expect("other values");
        if kind != Series {
            // So that the ids it ends with are those it is told again.
            sql::query(
                r#"DELETE FROM "BaseItemProviders" WHERE "ItemId" IN
                       (SELECT "Id" FROM "BaseItems" WHERE "Type" = ?1)"#,
            )
            .bind(stored_type_name(kind).expect("a stored kind"))
            .execute(library.db.writer())
            .await
            .expect("no ids");
        }
        library.refresh(path, "replace").await;
        check(kind, "refresh").await;
    }
}

/// An album's credits are its artists (`AlbumMetadataService.SetPeople`), but one
/// whose tracks name none keeps the people a provider credits.
#[tokio::test(flavor = "multi_thread")]
async fn an_album_without_artists_keeps_a_wasm_sources_cast() {
    let options = LibraryOptions {
        type_options: vec![TypeOptions {
            type_: Some("MusicAlbum".to_owned()),
            metadata_fetchers: vec![WATDB.to_owned()],
            ..TypeOptions::default()
        }],
        ..LibraryOptions::default()
    };
    let library = Library::holding(
        CollectionTypeOptions::music,
        &[("Untagged/01 Track.mp3", "0123456789")],
        options,
        LookupAnswer::Credits,
    )
    .await;
    library.scanner.scan_all().await.expect("scan");
    let album = library.row(BaseItemKind::MusicAlbum).await;
    library.has_the_plugins_credits(&album, "fr", "CA").await;
}

/// The provider manager's refresh of a box set asks the component as a scan
/// asks it of a movie: one that declares box sets fills what the row lacks and
/// records its id, one that declares only movies is not asked, and one that
/// fails fails no refresh and clears nothing, though the refresh is not
/// recorded as complete.
#[rstest::rstest]
#[case::declares_box_sets("BoxSet", LookupAnswer::Metadata, Some(FIXTURE_TAGLINE), true)]
#[case::declares_movies_only("Movie", LookupAnswer::Metadata, None, true)]
#[case::fails("BoxSet", LookupAnswer::Down, None, false)]
#[tokio::test(flavor = "multi_thread")]
async fn a_box_sets_refresh_asks_a_wasm_source_that_declares_it(
    #[case] kind: &str,
    #[case] answer: LookupAnswer,
    #[case] tagline: Option<&str>,
    #[case] complete: bool,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let host = load_watdb(&tmp.path().join("plugins"), kind, answer).await;
    let db = test_db().await;
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ItemTypeLookup::new()),
    ));
    let id = Uuid::from_u128(0x1773);
    persistence
        .save_items(&[BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            type_: ferrofin_core::item_type_lookup::stored_type_name(BaseItemKind::BoxSet)
                .expect("a stored kind")
                .to_owned(),
            name: Some("A Collection".to_owned()),
            overview: Some("Stored.".to_owned()),
            ..BaseItemEntity::default()
        }])
        .await
        .expect("save the box set");
    let providers = LocalProviderManager::new(Vec::new())
        .with_dynamic_fetchers(host.provider_names())
        .with_dynamic_providers(host.metadata_providers())
        .with_remote_images(
            // Nothing here for a box set: a miss, not a failure.
            Arc::new(TmdbClient::new().with_base_url(&Tmdb::spawn().base)),
            Arc::clone(&items),
        )
        .with_image_store(persistence.clone(), tmp.path().join("metadata"));
    providers
        .refresh_full_item(id, &dashboard("missing"))
        .await
        .expect("a plugin never fails the refresh");

    let row = items
        .retrieve_item(id)
        .await
        .expect("read")
        .expect("the box set");
    assert_eq!(row.overview.as_deref(), Some("Stored."));
    assert_eq!(row.tagline.as_deref(), tagline);
    assert_eq!(row.date_last_refreshed.is_some(), complete);
    let ids = persistence
        .provider_ids_for_items(&[id])
        .await
        .expect("ids")
        .remove(&id)
        .unwrap_or_default();
    assert_eq!(
        ids.contains(&("WatDb".to_owned(), "w1".to_owned())),
        tagline.is_some(),
        "{ids:?}"
    );
}
