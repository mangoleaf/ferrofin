//! One item's failure stays that item's, as upstream's per-child `catch` in
//! `LimitedConcurrencyLibraryScheduler.ProcessItem` keeps it: the rest of the
//! walk, the prune, the closing passes and the `LibraryChanged` push still run.
//!
//! - a Series or Season row the decoder rejects: its children read it as their
//!   parent, and the read fails on every scan, so the scan must not depend on
//!   it: a child keeps its own values (`FindSeriesName` for a parent that is
//!   not there);
//! - a write that fails for one item, before or after its row is saved: the
//!   item is skipped and the next scan refreshes it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ferrofin_core::event_manager::consumer_done;
use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id};
use ferrofin_core::item_visibility::ItemVisibility;
use ferrofin_core::library_changed_notifier::LibraryChangedNotifier;
use ferrofin_core::{
    FerrofinEventManager, FerrofinItemPersistenceService, FerrofinItemRepository,
    FerrofinVirtualFolderManager, LibraryScanner, LocalizationManager, ScanOutcome,
};
use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_db::test_support::test_db;
use ferrofin_db::test_support::writes::{allow_writes, refuse_writes};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_traits::events::EventManager;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::persistence::ItemRepository;
use ferrofin_traits::providers::{
    DynamicMetadataLookup, DynamicMetadataProvider, DynamicMetadataResult,
};
use rstest::rstest;

/// A shows library and a movies library on one database, scanned the way the
/// server wires it: with the item repository and the hierarchy-aware rating
/// resolver, whose reads an undecodable parent fails.
struct Fixture {
    _tmp: tempfile::TempDir,
    db: Database,
    shows: PathBuf,
    movies: PathBuf,
    libraries: Arc<dyn VirtualFolderManager>,
    scanner: LibraryScanner,
    notifier: Arc<LibraryChangedNotifier>,
    changes: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_sources(Vec::new()).await
    }

    /// With `sources` registered as remote metadata providers.
    async fn with_sources(sources: Vec<Arc<dyn DynamicMetadataProvider>>) -> Self {
        let tmp = tempfile::tempdir().expect("tmp");
        let shows = tmp.path().join("shows");
        let movies = tmp.path().join("movies");
        std::fs::create_dir_all(&shows).expect("shows");
        std::fs::create_dir_all(&movies).expect("movies");
        let db = test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("default"))
                .with_item_store(persistence.clone()),
        );
        add_library(&vf, "Shows", CollectionTypeOptions::tvshows, &shows).await;
        add_library(&vf, "Movies", CollectionTypeOptions::movies, &movies).await;
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        let visibility = Arc::new(ItemVisibility::new(
            db.clone(),
            Arc::clone(&items),
            Arc::new(LocalizationManager::new("US")),
            tmp.path().join("data").to_string_lossy().into_owned(),
        ));
        let events = FerrofinEventManager::new();
        let changes: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&changes);
        events.subscribe(
            "LibraryChanged",
            Arc::new(move |payload: &str| {
                sink.lock()
                    .expect("sink")
                    .push(serde_json::from_str(payload).expect("json"));
                consumer_done()
            }),
        );
        let events = Arc::new(events);
        let notifier = Arc::new(LibraryChangedNotifier::new(
            Arc::clone(&events) as Arc<dyn EventManager>,
            std::time::Duration::from_secs(3600),
        ));
        let files = Arc::new(FerrofinFileSystem::new());
        let scanner = LibraryScanner::new(Arc::clone(&vf), files, persistence)
            .with_items(items)
            .with_localization(Arc::new(LocalizationManager::new("US")))
            .with_rating_resolver(visibility)
            .with_events(events as Arc<dyn EventManager>)
            .with_change_notifier(Arc::clone(&notifier))
            .with_dynamic_providers(sources);
        Self {
            _tmp: tmp,
            db,
            shows,
            movies,
            libraries: vf,
            scanner,
            notifier,
            changes,
        }
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, body).expect("write");
    }

    fn movie(&self, name: &str) -> PathBuf {
        let path = self.movies.join(format!("{name}.mkv"));
        Self::write(&path, "");
        path
    }

    fn episode(&self, show: &str, number: u32) -> PathBuf {
        let path = self.episode_path(show, number);
        Self::write(&path, "");
        path
    }

    fn episode_path(&self, show: &str, number: u32) -> PathBuf {
        self.shows
            .join(show)
            .join("Season 1")
            .join(format!("{show} S01E{number:02}.mkv"))
    }

    /// Every id announced as added since the last call.
    async fn added(&self) -> Vec<String> {
        self.notifier.flush().await;
        self.changes
            .lock()
            .expect("changes")
            .drain(..)
            .flat_map(|c| c["ItemsAdded"].as_array().cloned().unwrap_or_default())
            .map(|v| v.as_str().unwrap_or_default().to_owned())
            .collect()
    }

    async fn run(&self, sql: &str) {
        sql::query(sql::AssertSqlSafe(sql))
            .execute(self.db.pool())
            .await
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
    }

    /// The libraries recorded as gone over by this build.
    async fn recorded(&self) -> Vec<String> {
        sql::query_scalar(
            r#"SELECT b."Name" FROM "BaseItems" b JOIN "FerrofinMeta" m
                 ON m."Key" = 'library_scanned_by:' || b."Id" ORDER BY b."Name""#,
        )
        .fetch_all(self.db.pool())
        .await
        .expect("recorded")
    }

    /// Leaves the rows as an older build does, which recorded no scan.
    async fn forget_the_scans(&self) {
        self.run(r#"DELETE FROM "FerrofinMeta" WHERE "Key" LIKE 'library_scanned_by:%'"#)
            .await;
    }

    /// Makes the next scans refresh the row named `name`, and fail to.
    async fn refuse_to_save(&self, name: &str) {
        self.run(&format!(
            r#"UPDATE "BaseItems" SET "DateLastRefreshed" = NULL WHERE "Name" = '{name}'"#
        ))
        .await;
        let stored = format!(r#"OLD."Name" = '{name}'"#);
        refuse_writes(&self.db, r#"UPDATE ON "BaseItems""#, &stored).await;
    }

    /// A stored value the row decoder rejects, on the `kind` row of the
    /// series `show`. The scan upsert keeps a stored `DateCreated`, so it
    /// stays so.
    async fn corrupt(&self, kind: &str, show: &str) {
        let column = if kind == "Series" {
            "Name"
        } else {
            "SeriesName"
        };
        self.run(&format!(
            r#"UPDATE "BaseItems" SET "DateCreated" = 'not a date'
               WHERE "Type" LIKE '%.{kind}' AND "{column}" = '{show}'"#
        ))
        .await;
    }

    async fn refreshed(&self, path: &Path) -> Option<String> {
        sql::query_scalar(r#"SELECT "DateLastRefreshed" FROM "BaseItems" WHERE "Path" = ?1"#)
            .bind(path.to_string_lossy().into_owned())
            .fetch_one(self.db.pool())
            .await
            .expect("stamp")
    }

    async fn rating_score(&self, path: &Path) -> Option<i64> {
        sql::query_scalar(
            r#"SELECT "InheritedParentalRatingValue" FROM "BaseItems" WHERE "Path" = ?1"#,
        )
        .bind(path.to_string_lossy().into_owned())
        .fetch_one(self.db.pool())
        .await
        .expect("score")
    }

    /// `(Name, SeriesName, SeasonName)` of the row at `path`, without decoding
    /// the rest of it.
    async fn names(&self, path: &Path) -> Option<(String, Option<String>, Option<String>)> {
        sql::query_as(
            r#"SELECT "Name", "SeriesName", "SeasonName" FROM "BaseItems" WHERE "Path" = ?1"#,
        )
        .bind(path.to_string_lossy().into_owned())
        .fetch_optional(self.db.pool())
        .await
        .expect("names")
    }
}

async fn add_library(
    libraries: &Arc<dyn VirtualFolderManager>,
    name: &str,
    kind: CollectionTypeOptions,
    path: &Path,
) {
    let options = LibraryOptions {
        path_infos: vec![MediaPathInfo {
            path: path.to_string_lossy().into_owned(),
        }],
        ..LibraryOptions::default()
    };
    libraries
        .add_virtual_folder(name, Some(kind), &options)
        .await
        .expect("add library");
}

fn movie_id(path: &Path) -> String {
    derive_item_id(BaseItemKind::Movie, &path.to_string_lossy())
        .expect("movie id")
        .simple()
        .to_string()
}

// A Series or Season row the decoder rejects, followed by a new episode under
// it, a healthy series, a new movie and a deleted one in the other library.
// The row's children read it as their parent on every scan, so before the fix
// each scan ended there: nothing later was refreshed, and nothing was pruned.
// `FindSeriesName` answers the child's own name when the parent is not there.
#[rstest]
#[case::series("Series")]
#[case::season("Season")]
#[tokio::test]
async fn an_undecodable_parent_stops_nothing_else(#[case] kind: &str) {
    let fx = Fixture::new().await;
    let existing = fx.episode("Corrupt", 1);
    fx.episode("Healthy", 1);
    let doomed = fx.movie("Doomed");
    fx.movie("Kept");
    fx.scanner.scan_all().await.expect("first scan");
    fx.added().await;

    fx.corrupt(kind, "Corrupt").await;
    let new_episode = fx.episode("Corrupt", 2);
    let later_episode = fx.episode("Healthy", 2);
    let new_movie = fx.movie("Newcomer");
    std::fs::remove_file(&doomed).expect("delete");

    let rescan = fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(rescan.skipped, 0, "a child of the row is refreshed");
    assert_eq!(rescan.removed, 1, "the deleted movie is pruned");
    assert!(fx.names(&doomed).await.is_none());
    assert!(fx.names(&new_movie).await.is_some(), "the later library");
    assert!(fx.names(&later_episode).await.is_some(), "the later series");
    let (episode, series, season) = fx.names(&new_episode).await.expect("the new episode");
    assert_eq!(episode, "Corrupt S01E02");
    assert_eq!(series.as_deref(), Some("Corrupt"), "its own name stays");
    assert_eq!(season.as_deref(), Some("Season 1"), "its own name stays");
    assert_eq!(
        fx.added().await.len(),
        3,
        "the push still announces what the scan added"
    );

    // The row stays bad, and the same scan keeps working.
    fx.scanner.scan_all().await.expect("scan after that");
    assert_eq!(
        fx.names(&existing).await.expect("existing").1.as_deref(),
        Some("Corrupt")
    );
}

// The key a series settled on comes from its provider ids, which a series the
// scan could not refresh does not settle: its children keep the key the row
// holds, not the plan's, or they would leave their series' Next Up and played
// counts for as long as the row stays bad.
#[tokio::test]
async fn children_of_an_undecodable_series_keep_its_stored_key() {
    let fx = Fixture::new().await;
    let episode = fx.episode("Corrupt", 1);
    fx.scanner.scan_all().await.expect("first scan");
    fx.run(
        r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = 'settled-key'
           WHERE "Type" LIKE '%.Series'"#,
    )
    .await;
    fx.run(
        r#"UPDATE "BaseItems" SET "SeriesPresentationUniqueKey" = 'settled-key'
           WHERE "Type" LIKE '%.Season' OR "Type" LIKE '%.Episode'"#,
    )
    .await;
    fx.corrupt("Series", "Corrupt").await;
    let new_episode = fx.episode("Corrupt", 2);

    fx.scanner.scan_all().await.expect("rescan");

    for path in [&episode, &new_episode] {
        let key: Option<String> = sql::query_scalar(
            r#"SELECT "SeriesPresentationUniqueKey" FROM "BaseItems" WHERE "Path" = ?1"#,
        )
        .bind(path.to_string_lossy().into_owned())
        .fetch_one(fx.db.pool())
        .await
        .expect("key");
        assert_eq!(key.as_deref(), Some("settled-key"), "{}", path.display());
    }
}

// A season's name goes with its row, so its episodes keep the one they have.
#[tokio::test]
async fn an_episode_of_an_undecodable_season_keeps_its_season_name() {
    let fx = Fixture::new().await;
    let episode = fx.episode("Show", 1);
    fx.scanner.scan_all().await.expect("first scan");
    let before = fx.names(&episode).await.expect("episode").2;
    fx.corrupt("Season", "Show").await;
    fx.episode("Show", 2);

    fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(fx.names(&episode).await.expect("episode").2, before);
}

// A child's rating score reads its whole parent chain, which an undecodable
// parent fails: the child is still scored, from its own rating.
#[tokio::test]
async fn a_child_of_an_undecodable_series_is_still_rated() {
    let fx = Fixture::new().await;
    fx.episode("Corrupt", 1);
    fx.scanner.scan_all().await.expect("first scan");
    fx.corrupt("Series", "Corrupt").await;
    let new_episode = fx.episode("Corrupt", 2);
    Fixture::write(
        &new_episode.with_extension("nfo"),
        "<episodedetails><title>Rated</title><mpaa>TV-MA</mpaa></episodedetails>",
    );

    fx.scanner.scan_all().await.expect("rescan");

    let (rating, score): (Option<String>, Option<i64>) = sql::query_as(
        r#"SELECT "OfficialRating", "InheritedParentalRatingValue" FROM "BaseItems"
           WHERE "Path" = ?1"#,
    )
    .bind(new_episode.to_string_lossy().into_owned())
    .fetch_one(fx.db.pool())
    .await
    .expect("row");
    assert_eq!(rating.as_deref(), Some("TV-MA"));
    assert_eq!(
        score,
        LocalizationManager::new("US")
            .get_rating_score("TV-MA", None)
            .map(|score| i64::from(score.score))
    );
}

// Stored and new children with no rating of their own inherit their series'.
// The chain that scores them cannot be read, and a bad row must not lift a
// restriction: a NULL score is an unrated item to the max-rating filters.
#[tokio::test]
async fn a_child_of_an_undecodable_series_keeps_the_inherited_rating() {
    let fx = Fixture::new().await;
    let existing = fx.episode("Corrupt", 1);
    Fixture::write(
        &fx.shows.join("Corrupt").join("tvshow.nfo"),
        "<tvshow><title>Corrupt</title><mpaa>TV-MA</mpaa></tvshow>",
    );
    fx.scanner.scan_all().await.expect("first scan");
    let score = LocalizationManager::new("US")
        .get_rating_score("TV-MA", None)
        .map(|score| i64::from(score.score));
    assert!(score.is_some());
    assert_eq!(
        fx.rating_score(&existing).await,
        score,
        "the setup inherits"
    );
    fx.corrupt("Series", "Corrupt").await;
    let new_episode = fx.episode("Corrupt", 2);
    // Refreshed anew, so the stored child is scored again too.
    std::fs::write(&existing, b"grown").expect("grow");

    fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(fx.rating_score(&existing).await, score, "the stored child");
    assert_eq!(fx.rating_score(&new_episode).await, score, "the new child");
}

// A loose episode's `ParentId` is the series, but it inherits through its
// season, which may carry a rating of its own.
#[tokio::test]
async fn a_loose_episode_inherits_through_its_season() {
    let fx = Fixture::new().await;
    let show = fx.shows.join("Corrupt");
    Fixture::write(&show.join("Corrupt S01E01.mkv"), "");
    fx.scanner.scan_all().await.expect("first scan");
    let score = LocalizationManager::new("US")
        .get_rating_score("TV-MA", None)
        .map(|score| i64::from(score.score));
    fx.run(
        r#"UPDATE "BaseItems" SET "InheritedParentalRatingValue" = 5
           WHERE "Type" LIKE '%.Series'"#,
    )
    .await;
    fx.run(&format!(
        r#"UPDATE "BaseItems" SET "OfficialRating" = 'TV-MA',
               "InheritedParentalRatingValue" = {}
           WHERE "Type" LIKE '%.Season'"#,
        score.expect("score")
    ))
    .await;
    fx.corrupt("Series", "Corrupt").await;
    let new_episode = show.join("Corrupt S01E02.mkv");
    Fixture::write(&new_episode, "");

    fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(fx.rating_score(&new_episode).await, score);
}

// A watcher's path-scoped scan takes the same road.
#[tokio::test]
async fn a_scoped_scan_refreshes_a_child_of_an_undecodable_series() {
    let fx = Fixture::new().await;
    fx.episode("Corrupt", 1);
    fx.scanner.scan_all().await.expect("first scan");
    fx.corrupt("Series", "Corrupt").await;
    let new_episode = fx.episode("Corrupt", 2);

    fx.scanner
        .scan_paths(&[new_episode.to_string_lossy().into_owned()])
        .await
        .expect("scoped scan");

    assert!(fx.names(&new_episode).await.is_some());
}

// Every item's rating score reads its library's row.
#[tokio::test]
async fn an_undecodable_library_row_stops_nothing_else() {
    let fx = Fixture::new().await;
    fx.episode("Show", 1);
    let doomed = fx.movie("Doomed");
    fx.scanner.scan_all().await.expect("first scan");
    fx.run(
        r#"UPDATE "BaseItems" SET "DateCreated" = 'not a date'
           WHERE "Type" LIKE '%.CollectionFolder' AND "Name" = 'Shows'"#,
    )
    .await;
    let new_episode = fx.episode("Show", 2);
    let new_movie = fx.movie("Newcomer");
    std::fs::remove_file(&doomed).expect("delete");

    let rescan = fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(rescan.removed, 1);
    assert!(fx.names(&new_episode).await.is_some());
    assert!(fx.names(&new_movie).await.is_some());
}

/// The messages of the warnings emitted while it is the default subscriber.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Message<'a>(&'a mut String);
        impl tracing::field::Visit for Message<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    *self.0 = format!("{value:?}");
                }
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut message = String::new();
            event.record(&mut Message(&mut message));
            self.0.lock().expect("warnings").push(message);
        }
    }
}

// Every child of the row misses the name cache, so without a remembered miss
// each one would read the row and warn about it again.
#[tokio::test]
async fn an_undecodable_parent_is_asked_for_once_per_scan() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let fx = Fixture::new().await;
    fx.episode("Corrupt", 1);
    fx.episode("Corrupt", 2);
    fx.episode("Corrupt", 3);
    fx.scanner.scan_all().await.expect("first scan");
    fx.corrupt("Series", "Corrupt").await;

    let warnings = Warnings::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(warnings.clone()));
    fx.scanner.scan_all().await.expect("rescan");

    let warned = warnings.0.lock().expect("warnings").clone();
    assert_eq!(
        warned
            .iter()
            .filter(|message| {
                message.contains("could not read a parent row")
                    || message.contains("could not read series display order")
            })
            .count(),
        1,
        "{warned:?}"
    );
}

/// A remote metadata source that answers every episode.
struct EpisodeDb;

#[async_trait::async_trait]
impl DynamicMetadataProvider for EpisodeDb {
    fn name(&self) -> &'static str {
        "EpisodeDb"
    }

    async fn lookup(
        &self,
        item: &DynamicMetadataLookup,
    ) -> Result<Option<DynamicMetadataResult>, ferrofin_traits::error::ServiceError> {
        Ok((item.kind == "Episode").then(|| DynamicMetadataResult {
            overview: Some("From EpisodeDb.".to_owned()),
            ..DynamicMetadataResult::default()
        }))
    }
}

// A child's metadata locale walks its parents (`GetPreferredMetadataLanguage`),
// which end at a row that cannot be read as at one that is not there: its
// children still get their remote metadata and the stamp that keeps the next
// scan from asking again, and the row is warned about once, not per child.
#[rstest]
#[case::series("Series")]
#[case::season("Season")]
#[tokio::test]
async fn children_of_an_undecodable_parent_get_remote_metadata(#[case] kind: &str) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let fx = Fixture::with_sources(vec![Arc::new(EpisodeDb)]).await;
    fx.episode("Corrupt", 1);
    fx.scanner.scan_all().await.expect("first scan");
    fx.corrupt(kind, "Corrupt").await;
    let new_episodes = [fx.episode("Corrupt", 2), fx.episode("Corrupt", 3)];

    let warnings = Warnings::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(warnings.clone()));
    fx.scanner.scan_all().await.expect("rescan");

    let warned = warnings.0.lock().expect("warnings").clone();
    assert!(
        !warned.iter().any(|message| message.contains("locale")),
        "{warned:?}"
    );
    assert_eq!(
        warned
            .iter()
            .filter(|message| {
                message.contains("could not read a parent row")
                    || message.contains("could not read series display order")
            })
            .count(),
        1,
        "{warned:?}"
    );
    for path in &new_episodes {
        let overview: Option<String> =
            sql::query_scalar(r#"SELECT "Overview" FROM "BaseItems" WHERE "Path" = ?1"#)
                .bind(path.to_string_lossy().into_owned())
                .fetch_one(fx.db.pool())
                .await
                .expect("overview");
        assert_eq!(overview.as_deref(), Some("From EpisodeDb."), "{path:?}");
        assert!(fx.refreshed(path).await.is_some(), "{path:?} is stamped");
    }
}

// A season's full refresh takes its premiere date from its episodes, which it
// lists through its series (`Season.GetEpisodes`). A series row that cannot be
// read counts as none there too, whose season lists no episodes and keeps its
// date: the season is refreshed and stamped rather than skipped on every scan,
// and the row is warned about once.
#[tokio::test]
async fn a_season_of_an_undecodable_series_is_refreshed() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let fx = Fixture::new().await;
    fx.episode("Corrupt", 1);
    fx.scanner.scan_all().await.expect("first scan");
    fx.corrupt("Series", "Corrupt").await;
    // A first refresh is a full one, which derives the date from the episodes.
    fx.run(
        r#"UPDATE "BaseItems" SET "DateLastRefreshed" = NULL,
               "PremiereDate" = '2001-02-03 00:00:00.0000000', "ProductionYear" = 2001
           WHERE "Type" LIKE '%.Season'"#,
    )
    .await;

    let warnings = Warnings::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(warnings.clone()));
    let rescan = fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(rescan.skipped, 0, "the season is not skipped");
    let season = fx.shows.join("Corrupt").join("Season 1");
    assert!(
        fx.refreshed(&season).await.is_some(),
        "the season is stamped"
    );
    let dates: (Option<String>, Option<i64>) = sql::query_as(
        r#"SELECT substr("PremiereDate", 1, 10), "ProductionYear" FROM "BaseItems"
           WHERE "Path" = ?1"#,
    )
    .bind(season.to_string_lossy().into_owned())
    .fetch_one(fx.db.pool())
    .await
    .expect("dates");
    assert_eq!(
        dates,
        (Some("2001-02-03".to_owned()), Some(2001)),
        "the season keeps its date"
    );
    let warned = warnings.0.lock().expect("warnings").clone();
    assert_eq!(
        warned
            .iter()
            .filter(|message| {
                message.contains("could not read a parent row")
                    || message.contains("could not read series display order")
            })
            .count(),
        1,
        "{warned:?}"
    );
}

// A write that fails for one new item skips that item alone. It is neither
// counted as created nor announced, it stays out of the prune, and the next
// scan creates it.
#[tokio::test]
async fn a_failed_save_skips_only_that_item() {
    let fx = Fixture::new().await;
    let doomed = fx.movie("Doomed");
    fx.scanner.scan_all().await.expect("first scan");
    fx.added().await;
    refuse_writes(
        &fx.db,
        r#"INSERT ON "BaseItems""#,
        r#"NEW."Name" = 'Broken'"#,
    )
    .await;
    let broken = fx.movie("Broken");
    let later = fx.movie("Later");
    std::fs::remove_file(&doomed).expect("delete");

    let rescan = fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(
        rescan,
        ScanOutcome {
            created: 1,
            removed: 1,
            skipped: 1,
            ..ScanOutcome::default()
        }
    );
    assert!(fx.names(&broken).await.is_none());
    assert!(fx.names(&later).await.is_some(), "the item after it");
    assert!(fx.names(&doomed).await.is_none(), "the prune ran");
    assert_eq!(fx.added().await, vec![movie_id(&later)]);

    allow_writes(&fx.db).await;
    let retry = fx.scanner.scan_all().await.expect("retry");
    assert_eq!(retry.created, 1, "the next scan creates it");
    assert_eq!(retry.skipped, 0);
    assert_eq!(fx.added().await, vec![movie_id(&broken)]);
}

// A failure after the row was saved must not leave it stamped as refreshed: a
// stamped row whose file did not change is not looked at again, so whatever
// the failed step owed would stay lost. Here the ancestor closure, written
// after the row: the stamp goes, and the next scan finishes the item. A row
// that was saved exists, so a new one is still announced.
#[rstest]
#[case::new_item(true)]
#[case::stored_item(false)]
#[tokio::test]
async fn a_failure_after_the_row_is_saved_leaves_the_item_to_retry(#[case] new: bool) {
    let fx = Fixture::new().await;
    let stored = fx.movie("Stored");
    fx.scanner.scan_all().await.expect("first scan");
    fx.added().await;
    let failing = if new {
        fx.movie("Fresh")
    } else {
        stored.clone()
    };
    if !new {
        // A lost closure: the scan saves the row, then writes the closure.
        fx.run(r#"DELETE FROM "AncestorIds" WHERE "ItemId" IN (SELECT "Id" FROM "BaseItems" WHERE "Name" = 'Stored')"#)
            .await;
        assert!(
            fx.refreshed(&stored).await.is_some(),
            "the row starts stamped"
        );
    }
    refuse_writes(
        &fx.db,
        r#"INSERT ON "AncestorIds""#,
        &format!(
            r#"NEW."ItemId" = (SELECT "Id" FROM "BaseItems" WHERE "Path" = '{}')"#,
            failing.to_string_lossy()
        ),
    )
    .await;

    let rescan = fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(rescan.skipped, 1);
    assert_eq!(rescan.created, 0);
    assert!(fx.names(&failing).await.is_some(), "the row was saved");
    assert_eq!(fx.refreshed(&failing).await, None, "no stamp");
    assert_eq!(
        fx.added().await,
        if new {
            vec![movie_id(&failing)]
        } else {
            Vec::new()
        }
    );

    allow_writes(&fx.db).await;
    let retry = fx.scanner.scan_all().await.expect("retry");
    assert_eq!(retry.skipped, 0);
    assert_eq!(retry.updated, 1, "the next scan finishes it");
    assert!(fx.refreshed(&failing).await.is_some(), "stamped now");
    let closure: i64 = sql::query_scalar(
        r#"SELECT COUNT(*) FROM "AncestorIds" WHERE "ItemId" =
           (SELECT "Id" FROM "BaseItems" WHERE "Path" = ?1)"#,
    )
    .bind(failing.to_string_lossy().into_owned())
    .fetch_one(fx.db.pool())
    .await
    .expect("closure");
    assert!(closure > 0, "and writes what it owed");
}

// A series whose save fails has settled on a key its row does not hold, so its
// children stay on the key the row does hold.
#[tokio::test]
async fn children_of_a_series_that_failed_to_save_keep_its_stored_key() {
    let fx = Fixture::new().await;
    fx.episode("Show", 1);
    fx.scanner.scan_all().await.expect("first scan");
    fx.run(
        r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = 'settled-key',
               "DateLastRefreshed" = NULL
           WHERE "Type" LIKE '%.Series'"#,
    )
    .await;
    fx.run(
        r#"UPDATE "BaseItems" SET "SeriesPresentationUniqueKey" = 'settled-key'
           WHERE "Type" LIKE '%.Season' OR "Type" LIKE '%.Episode'"#,
    )
    .await;
    refuse_writes(
        &fx.db,
        r#"UPDATE ON "BaseItems""#,
        r#"OLD."Type" LIKE '%.Series'"#,
    )
    .await;
    let new_episode = fx.episode("Show", 2);

    let rescan = fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(rescan.skipped, 1);
    let key: Option<String> = sql::query_scalar(
        r#"SELECT "SeriesPresentationUniqueKey" FROM "BaseItems" WHERE "Path" = ?1"#,
    )
    .bind(new_episode.to_string_lossy().into_owned())
    .fetch_one(fx.db.pool())
    .await
    .expect("key");
    assert_eq!(key.as_deref(), Some("settled-key"));
}

// A series' save writes its row and then pushes its name to its children. When
// the push fails the row already carries this refresh's file facts, so it must
// be left unstamped even though the save itself reported the failure.
#[tokio::test]
async fn a_save_that_fails_after_writing_the_row_leaves_it_to_retry() {
    let fx = Fixture::new().await;
    fx.episode("Show", 1);
    let series = fx.shows.join("Show");
    fx.scanner.scan_all().await.expect("first scan");
    fx.run(r#"UPDATE "BaseItems" SET "DateLastRefreshed" = NULL WHERE "Type" LIKE '%.Series'"#)
        .await;
    fx.run(r#"UPDATE "BaseItems" SET "SeriesName" = 'Stale' WHERE "Type" LIKE '%.Season'"#)
        .await;
    refuse_writes(
        &fx.db,
        r#"UPDATE OF "SeriesName" ON "BaseItems""#,
        r#"OLD."Type" LIKE '%.Season'"#,
    )
    .await;

    let rescan = fx.scanner.scan_all().await.expect("rescan");

    assert!(rescan.skipped > 0);
    assert_eq!(fx.refreshed(&series).await, None, "no stamp");

    allow_writes(&fx.db).await;
    let retry = fx.scanner.scan_all().await.expect("retry");
    assert_eq!(retry.skipped, 0);
    assert!(fx.refreshed(&series).await.is_some(), "stamped now");
}

// A library counts as gone over by this build, which is what lets a delete
// remove files there, unless the scan skipped a row of it that was stored
// before: an older build may have written that one. An item the database never
// takes has no row and holds nothing back, nor does one of another library.
#[tokio::test]
async fn only_a_skipped_row_keeps_its_library_from_being_recorded() {
    let fx = Fixture::new().await;
    refuse_writes(
        &fx.db,
        r#"INSERT ON "BaseItems""#,
        r#"NEW."Name" = 'Broken'"#,
    )
    .await;
    fx.movie("Broken");
    fx.movie("Stored");
    fx.episode("Broken", 1);

    for scan in ["first", "second"] {
        let outcome = fx.scanner.scan_all().await.expect(scan);
        assert_eq!(outcome.skipped, 4, "a movie, a series and its children");
        assert_eq!(fx.recorded().await, ["Movies", "Shows"], "{scan}");
    }

    // A stored row the scan cannot write now, in a library recorded before: the
    // record stays, and on purpose. It says that a scan of this layout
    // generation wrote every row of the library once, this one too.
    fx.refuse_to_save("Stored").await;
    let outcome = fx.scanner.scan_all().await.expect("a scan of its own rows");
    assert_eq!(outcome.skipped, 5);
    assert_eq!(fx.recorded().await, ["Movies", "Shows"]);

    fx.forget_the_scans().await;
    let outcome = fx.scanner.scan_all().await.expect("a scan of old rows");
    assert_eq!(outcome.skipped, 5);
    assert_eq!(fx.recorded().await, ["Shows"]);

    allow_writes(&fx.db).await;
    fx.scanner.scan_all().await.expect("retry");
    assert_eq!(fx.recorded().await, ["Movies", "Shows"]);
}

// One library's folder may lie inside another's, and the scan refreshes an item
// in both once. Either library may be removed later, so a row it skipped keeps
// both from being recorded.
#[tokio::test]
async fn a_skipped_row_in_two_libraries_keeps_both_from_being_recorded() {
    let fx = Fixture::new().await;
    let kids = fx.movies.join("Kids");
    let film = kids.join("Film (2001)").join("Film (2001).mkv");
    Fixture::write(&film, "");
    add_library(&fx.libraries, "Kids", CollectionTypeOptions::movies, &kids).await;
    fx.scanner.scan_all().await.expect("first scan");
    assert_eq!(fx.recorded().await, ["Kids", "Movies", "Shows"]);

    fx.forget_the_scans().await;
    let (name, ..) = fx.names(&film).await.expect("stored");
    fx.refuse_to_save(&name).await;
    let outcome = fx.scanner.scan_all().await.expect("a scan of old rows");
    assert_eq!(outcome.skipped, 1);
    assert_eq!(fx.recorded().await, ["Shows"]);
}

// A stored episode is skipped with the new season it belongs to, and it is what
// keeps its library from being recorded: the season has no row.
#[tokio::test]
async fn a_row_skipped_with_its_new_parent_keeps_its_library_from_being_recorded() {
    let fx = Fixture::new().await;
    fx.episode("Show", 1);
    fx.scanner.scan_all().await.expect("first scan");
    fx.forget_the_scans().await;
    for change in [
        r#"UPDATE "BaseItems" SET "ParentId" = "SeriesId", "SeasonId" = NULL
           WHERE "Type" LIKE '%.Episode'"#,
        r#"DELETE FROM "BaseItems" WHERE "Type" LIKE '%.Season'"#,
    ] {
        fx.run(change).await;
    }
    refuse_writes(
        &fx.db,
        r#"INSERT ON "BaseItems""#,
        r#"NEW."Type" LIKE '%.Season'"#,
    )
    .await;

    let outcome = fx.scanner.scan_all().await.expect("a scan of old rows");
    assert_eq!(outcome.skipped, 2, "the season and its episode");
    assert_eq!(fx.recorded().await, ["Movies"]);
}

// A new series that cannot be saved leaves nothing for its seasons and episodes
// to hang off: `RefreshChildMetadata` does not recurse into it, and a child's
// ancestor closure would fail on its foreign key after the child's row was
// saved. They wait for the next scan, with the rest of the walk going on.
#[tokio::test]
async fn a_new_series_that_fails_takes_its_children_along() {
    let fx = Fixture::new().await;
    fx.scanner.scan_all().await.expect("first scan");
    refuse_writes(
        &fx.db,
        r#"INSERT ON "BaseItems""#,
        r#"NEW."Name" = 'Broken'"#,
    )
    .await;
    let child = fx.episode("Broken", 1);
    let later = fx.episode("Later", 1);

    let rescan = fx.scanner.scan_all().await.expect("rescan");

    assert_eq!(rescan.skipped, 3, "the series, its season and its episode");
    assert!(fx.names(&child).await.is_none(), "no orphan");
    assert!(fx.names(&later).await.is_some(), "the walk went on");

    allow_writes(&fx.db).await;
    let retry = fx.scanner.scan_all().await.expect("retry");
    assert_eq!(retry.created, 3);
    assert_eq!(retry.skipped, 0);
    assert!(fx.names(&child).await.is_some());
}

// Identify's Apply awaits the refresh of one item, and upstream's
// `item.RefreshMetadata` throws to it: only `Folder.RunTasks`' children are
// caught. A refresh that applied nothing must not report success.
#[tokio::test]
async fn an_item_refresh_ends_with_its_items_failure() {
    use ferrofin_core::{ScanCancel, ScanRun};
    use ferrofin_traits::library::ScanTarget;
    use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
    let fx = Fixture::new().await;
    let movie = fx.movie("Stored");
    fx.scanner.scan_all().await.expect("first scan");
    let options = MetadataRefreshOptions {
        replace_all_metadata: true,
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    let none = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::None,
        image_refresh_mode: MetadataRefreshMode::None,
        ..MetadataRefreshOptions::default()
    };
    refuse_writes(
        &fx.db,
        r#"UPDATE OF "Name" ON "BaseItems""#,
        r#"OLD."Name" = 'Stored'"#,
    )
    .await;

    let refreshed = fx
        .scanner
        .scan_target(
            &ScanTarget::Items(vec![movie.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &none, &ScanCancel::new())
                .with_passes(ferrofin_core::ScanPasses::Touched),
        )
        .await;

    assert!(refreshed.is_err(), "{refreshed:?}");

    // A folder's refresh of the same item goes through `Folder.RunTasks`.
    let folder = fx
        .scanner
        .scan_target(
            &ScanTarget::Paths(vec![fx.movies.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &none, &ScanCancel::new())
                .with_passes(ferrofin_core::ScanPasses::Touched),
        )
        .await
        .expect("folder refresh");
    assert_eq!(folder.skipped, 1);

    // The refresh of a new item whose new parent cannot be saved applied
    // nothing either, though the item itself never ran.
    refuse_writes(
        &fx.db,
        r#"INSERT ON "BaseItems""#,
        r#"NEW."Type" LIKE '%.Series'"#,
    )
    .await;
    let episode = fx.episode("New", 1);
    let refreshed = fx
        .scanner
        .scan_target(
            &ScanTarget::Items(vec![episode.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &none, &ScanCancel::new())
                .with_passes(ferrofin_core::ScanPasses::Touched),
        )
        .await;
    assert!(refreshed.is_err(), "{refreshed:?}");
    assert!(fx.names(&episode).await.is_none());
}

/// The options of an Identify's Apply, and of the folders above it.
fn identify_options() -> (
    ferrofin_traits::providers::MetadataRefreshOptions,
    ferrofin_traits::providers::MetadataRefreshOptions,
) {
    use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
    (
        MetadataRefreshOptions {
            replace_all_metadata: true,
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            ..MetadataRefreshOptions::default()
        },
        MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::None,
            image_refresh_mode: MetadataRefreshMode::None,
            ..MetadataRefreshOptions::default()
        },
    )
}

// A folder's Identify runs through `ScanTarget::Paths`, and
// `ProviderManager.RefreshItem` awaits the folder's own `RefreshMetadata` with
// no catch: the chosen ids are written by that save alone, so a caller told it
// worked would have lost them for good.
#[tokio::test]
async fn a_folder_refresh_ends_with_the_folders_own_failure() {
    use ferrofin_core::{ScanCancel, ScanRun};
    use ferrofin_traits::library::ScanTarget;
    let fx = Fixture::new().await;
    fx.episode("Show", 1);
    let series = fx.shows.join("Show");
    fx.scanner.scan_all().await.expect("first scan");
    let (options, none) = identify_options();
    refuse_writes(
        &fx.db,
        r#"UPDATE OF "Name" ON "BaseItems""#,
        r#"OLD."Type" LIKE '%.Series'"#,
    )
    .await;

    let refreshed = fx
        .scanner
        .scan_target(
            &ScanTarget::Paths(vec![series.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &none, &ScanCancel::new())
                .with_passes(ferrofin_core::ScanPasses::Touched),
        )
        .await;

    assert!(refreshed.is_err(), "{refreshed:?}");

    // The same root spelled with a trailing slash.
    let slashed = format!("{}/", series.to_string_lossy());
    let refreshed = fx
        .scanner
        .scan_target(
            &ScanTarget::Paths(vec![slashed]),
            ScanRun::new(&options, &none, &ScanCancel::new())
                .with_passes(ferrofin_core::ScanPasses::Touched),
        )
        .await;
    assert!(refreshed.is_err(), "{refreshed:?}");
}

// The library monitor's roots are nothing a caller asked for: nobody awaits
// them, and a failure at one must not turn its batch into a failed scan.
#[tokio::test]
async fn a_watcher_scan_skips_a_failed_item_at_its_root() {
    use ferrofin_core::{ScanCancel, ScanRun};
    use ferrofin_traits::library::ScanTarget;
    let fx = Fixture::new().await;
    fx.episode("Show", 1);
    let series = fx.shows.join("Show");
    fx.scanner.scan_all().await.expect("first scan");
    let (options, none) = identify_options();
    refuse_writes(
        &fx.db,
        r#"UPDATE OF "Name" ON "BaseItems""#,
        r#"OLD."Type" LIKE '%.Series'"#,
    )
    .await;

    let scan = fx
        .scanner
        .scan_target(
            &ScanTarget::Changed(vec![series.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &none, &ScanCancel::new())
                .with_passes(ferrofin_core::ScanPasses::Touched),
        )
        .await
        .expect("a watcher scan goes on");

    assert_eq!(scan.skipped, 1);
}

// `BaseItem.RefreshMetadata` catches what `RefreshedOwnedItems` throws, so a
// stacked movie's part that fails is logged and its Identify still succeeds.
#[tokio::test]
async fn a_refresh_survives_an_owned_parts_failure() {
    use ferrofin_core::{ScanCancel, ScanRun};
    use ferrofin_traits::library::ScanTarget;
    let fx = Fixture::new().await;
    let folder = fx.movies.join("Stacked (2001)");
    let first = folder.join("Stacked (2001) cd1.mkv");
    let second = folder.join("Stacked (2001) cd2.mkv");
    Fixture::write(&first, "");
    Fixture::write(&second, "");
    fx.scanner.scan_all().await.expect("first scan");
    assert!(fx.names(&second).await.is_some(), "the part has a row");
    let (options, none) = identify_options();
    refuse_writes(
        &fx.db,
        r#"UPDATE OF "Name" ON "BaseItems""#,
        &format!(r#"OLD."Path" = '{}'"#, second.to_string_lossy()),
    )
    .await;

    let refreshed = fx
        .scanner
        .scan_target(
            &ScanTarget::Items(vec![first.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &none, &ScanCancel::new())
                .with_passes(ferrofin_core::ScanPasses::Touched),
        )
        .await
        .expect("the primary refreshed");

    assert_eq!(refreshed.skipped, 1, "the part");
}

// A refresh stopped during its closing passes answers as stopped: its caller
// is told it did not finish, whatever it got through.
#[tokio::test]
async fn a_stopped_refresh_answers_as_stopped_over_a_failure() {
    use ferrofin_core::{ScanCancel, ScanRun};
    use ferrofin_traits::library::ScanTarget;
    let fx = Fixture::new().await;
    fx.episode("Show", 1);
    let series = fx.shows.join("Show");
    fx.scanner.scan_all().await.expect("first scan");
    let (options, none) = identify_options();
    refuse_writes(
        &fx.db,
        r#"UPDATE OF "Name" ON "BaseItems""#,
        r#"OLD."Type" LIKE '%.Series'"#,
    )
    .await;
    let cancel = Arc::new(ScanCancel::new());
    let stopper = Arc::clone(&cancel);
    // Past the walk's 96 %, inside the closing passes.
    let stop = move |percent: f64| {
        if percent > 96.0 {
            stopper.cancel();
        }
    };

    let refreshed = fx
        .scanner
        .scan_target(
            &ScanTarget::Paths(vec![series.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &none, &cancel)
                .with_progress(&stop)
                .with_passes(ferrofin_core::ScanPasses::Library),
        )
        .await
        .expect("a stop is no failure");

    assert!(refreshed.stopped);
    assert_eq!(refreshed.skipped, 1);
}
