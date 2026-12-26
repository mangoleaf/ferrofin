//! The TMDb missing/unaired episode provider (`TmdbMissingEpisodeProvider`,
//! Jellyfin v12.2), end to end through a scan: with the TMDb settings
//! page's options on and the library opted in, a series refresh creates a
//! virtual episode for each aired episode it lacks and each unaired one TMDb
//! lists, and a virtual season for a season it has nothing of; turned off,
//! the next refresh removes them again.
//!
//! One series (`Show`, TMDb 1399) with one season folder holding episode 1,
//! against a stand-in serving TheMovieDb under `/tmdb`.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id};
use ferrofin_core::scheduled_tasks::library::TmdbUpcomingEpisodesTask;
use ferrofin_core::{
    FerrofinItemCountService, FerrofinItemPersistenceService, FerrofinItemRepository,
    FerrofinLibraryManager, FerrofinPeopleRepository, FerrofinVirtualFolderManager, LibraryScanner,
    ScheduledTask as _, TaskProgress,
};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql::Backend;
use ferrofin_db::test_support::{incompressible, test_db};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_model::updates::{PackageInfo, RepositoryInfo};
use ferrofin_providers::{LocalProviderManager, TmdbClient};
use ferrofin_traits::ServiceError;
use ferrofin_traits::library::{LibraryManager as _, VirtualFolderManager};
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRepository};
use ferrofin_traits::plugins::{PluginDescriptor, PluginImage, PluginManager};
use ferrofin_traits::providers::{
    MetadataRefreshMode, MetadataRefreshOptions, ProviderManager as _,
};
use uuid::Uuid;

/// TheMovieDb's series, listing seasons 1 and 2.
const TMDB_SERIES: &str = r#"{"id": 1399, "name": "Show", "overview": "A show.",
    "first_air_date": "2011-04-17", "status": "Returning Series",
    "seasons": [{"season_number": 1, "episode_count": 3},
                {"season_number": 2, "episode_count": 1}]}"#;

/// TheMovieDb finds the series by name.
const TMDB_FOUND: &str = r#"{"results": [{"id": 1399, "name": "Show"}]}"#;

/// Season 1: episode 1 (the file the library has), episode 2 aired long
/// ago, episode 3 far in the future.
const TMDB_SEASON_1: &str = r#"{"id": 3624, "name": "Season 1", "air_date": "2011-04-17",
    "episodes": [
      {"id": 63056, "episode_number": 1, "name": "One", "air_date": "2011-04-17"},
      {"id": 63057, "episode_number": 2, "name": "Two", "overview": "Second.",
       "air_date": "2011-04-24"},
      {"id": 63058, "episode_number": 3, "name": "Three", "air_date": "2099-01-01"}]}"#;

/// Season 2: one episode, far in the future.
const TMDB_SEASON_2: &str = r#"{"id": 3625, "name": "Season 2", "air_date": "2099-02-01",
    "episodes": [
      {"id": 63060, "episode_number": 1, "name": "Next", "air_date": "2099-02-01"}]}"#;

/// The stand-in's answer to request line `line`; `None` is a 404.
fn answer(line: &str) -> Option<&'static str> {
    [
        ("/tmdb/search/tv", TMDB_FOUND),
        ("/tmdb/tv/1399/season/1?", TMDB_SEASON_1),
        ("/tmdb/tv/1399/season/2?", TMDB_SEASON_2),
        ("/tmdb/tv/1399?", TMDB_SERIES),
    ]
    .iter()
    .find(|(needle, _)| line.contains(needle))
    .map(|(_, body)| *body)
}

/// Starts the stand-in; returns its base URL.
fn spawn_tmdb() -> String {
    spawn_tmdb_naming("Two", "Two")
}

/// The same with `name` in place of `usual` wherever that is a name.
fn spawn_tmdb_naming(usual: &str, name: &str) -> String {
    let (usual, name) = (format!(r#""{usual}""#), format!(r#""{name}""#));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 8192];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let line = req.lines().next().unwrap_or_default().to_owned();
            let (status, payload) = answer(&line).map_or_else(
                || ("404 Not Found", "{}".to_owned()),
                |b| ("200 OK", b.replace(&usual, &name)),
            );
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
        }
    });
    format!("http://{addr}")
}

/// A plugin manager holding only the TMDb plugin's configuration, which a
/// test rewrites between scans.
struct TmdbSettings(Mutex<String>);

#[async_trait]
impl PluginManager for TmdbSettings {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, _id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok(None)
    }
    async fn enable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn disable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn remove_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_plugin_configuration(&self, id: Uuid) -> Result<Vec<u8>, ServiceError> {
        if id == ferrofin_providers::builtin_plugins::TMDB.id {
            Ok(self.0.lock().expect("settings").clone().into_bytes())
        } else {
            Err(ServiceError::not_found(format!("plugin {id}")))
        }
    }
    async fn set_plugin_configuration(
        &self,
        _id: Uuid,
        _config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn plugin_image(&self, _id: Uuid) -> Result<Option<PluginImage>, ServiceError> {
        Ok(None)
    }
    async fn get_repositories(&self) -> Result<Vec<RepositoryInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn set_repositories(
        &self,
        _repositories: Vec<RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn list_packages(&self) -> Result<Vec<PackageInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

/// The TMDb settings with the missing/unaired options as given, `libraries`
/// opted in.
fn settings(unaired: bool, missing: bool, libraries: &[&str]) -> String {
    serde_json::json!({
        "ImportUnairedEpisodes": unaired,
        "ImportMissingEpisodes": missing,
        "ImportSpecials": false,
        "EnabledMissingEpisodeLibraries": libraries,
        "MissingEpisodeRefreshIntervalDays": 7,
        "UpcomingEpisodeGracePeriodDays": 7,
    })
    .to_string()
}

/// `tv/Show/Season 1/Show S01E01.mkv` in a TV library.
struct Library {
    db: ferrofin_db::Database,
    vf: Arc<dyn VirtualFolderManager>,
    persistence: Arc<FerrofinItemPersistenceService>,
    items: Arc<dyn ItemRepository>,
    settings: Arc<TmdbSettings>,
    folder_id: String,
    tmp: std::path::PathBuf,
}

impl Library {
    async fn new(tmp: &Path) -> Self {
        let tv = tmp.join("tv");
        let season_dir = tv.join("Show").join("Season 1");
        std::fs::create_dir_all(&season_dir).expect("mkdir");
        std::fs::write(season_dir.join("Show S01E01.mkv"), b"0123456789").expect("write");
        let db = test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.join("views"))
                .with_item_store(persistence.clone()),
        );
        vf.add_virtual_folder(
            "TV",
            Some(CollectionTypeOptions::tvshows),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: tv.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("add library");
        let folder_id = vf
            .get_virtual_folders()
            .await
            .expect("folders")
            .into_iter()
            .find_map(|f| f.item_id)
            .expect("library item id");
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        Self {
            db,
            vf,
            persistence,
            items,
            settings: Arc::new(TmdbSettings(Mutex::new(settings(false, false, &[])))),
            folder_id,
            tmp: tmp.to_path_buf(),
        }
    }

    fn set(&self, json: String) {
        *self.settings.0.lock().expect("settings") = json;
    }

    /// A TMDb client against the stand-in at `base`, reading these settings.
    fn tmdb(&self, base: &str) -> Arc<TmdbClient> {
        let tmdb = TmdbClient::new()
            .with_base_url(&format!("{base}/tmdb"))
            .with_image_root(&format!("{base}/img"));
        tmdb.attach_plugin_manager(Arc::clone(&self.settings) as Arc<dyn PluginManager>);
        Arc::new(tmdb)
    }

    fn scanner(&self, base: &str) -> LibraryScanner {
        LibraryScanner::new(
            Arc::clone(&self.vf),
            Arc::new(FerrofinFileSystem::new()),
            self.persistence.clone(),
        )
        .with_items(Arc::clone(&self.items))
        .with_metadata(self.tmdb(base), self.tmp.join("metadata"))
    }

    /// [`Self::scanner`] with the provider manager the server gives it,
    /// which refreshes what has no file of its own.
    fn scanner_with_providers(&self, base: &str) -> LibraryScanner {
        self.scanner(base)
            .with_metadata_savers(Arc::new(providers(self, base)))
    }

    /// The library manager over [`Self::scanner`], as the server builds it.
    fn library(&self, base: &str) -> FerrofinLibraryManager {
        FerrofinLibraryManager::new(
            Arc::clone(&self.items),
            Arc::new(FerrofinItemCountService::new(self.db.clone())),
            self.persistence.clone(),
            Arc::new(FerrofinPeopleRepository::new(self.db.clone())),
        )
        .with_scanner(Arc::new(self.scanner(base)))
    }

    fn series_id(&self) -> Uuid {
        derive_item_id(
            BaseItemKind::Series,
            &self.tmp.join("tv").join("Show").to_string_lossy(),
        )
        .expect("series id")
    }

    fn season_1_id(&self) -> Uuid {
        derive_item_id(
            BaseItemKind::Season,
            &self
                .tmp
                .join("tv")
                .join("Show")
                .join("Season 1")
                .to_string_lossy(),
        )
        .expect("season id")
    }

    /// The upstream provider's id for its virtual season `season` or
    /// episode `episode` of it: `GetNewItemId(series.Id.ToString("N") +
    /// "Season" + n [+ "Episode" + m], type)`.
    fn provider_id(&self, season: i32, episode: Option<i32>) -> Uuid {
        let series = self.series_id().simple().to_string();
        match episode {
            None => derive_item_id(BaseItemKind::Season, &format!("{series}Season{season}")),
            Some(m) => derive_item_id(
                BaseItemKind::Episode,
                &format!("{series}Season{season}Episode{m}"),
            ),
        }
        .expect("id")
    }

    async fn row(&self, id: Uuid) -> Option<BaseItemEntity> {
        self.items.retrieve_item(id).await.expect("read")
    }

    /// The series' virtual episodes as `(season, episode)`, sorted.
    async fn virtual_episodes(&self) -> Vec<(i64, i64)> {
        let mut found: Vec<(i64, i64)> = self
            .items
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Episode],
                is_virtual_item: Some(true),
                ..Default::default()
            })
            .await
            .expect("query")
            .iter()
            .filter_map(|r| Some((r.parent_index_number?, r.index_number?)))
            .collect();
        found.sort_unstable();
        found
    }
}

/// `row`'s parent, parsed.
fn parent(row: &BaseItemEntity) -> Option<Uuid> {
    row.parent_id
        .as_deref()
        .and_then(|p| Uuid::parse_str(p).ok())
}

/// A name that is too long for the database costs a missing episode or its season that
/// name alone. SQLite stores it.
#[rstest::rstest]
#[case::an_episode("Two", 1, Some(2))]
#[case::a_season("Season 2", 2, None)]
#[tokio::test]
async fn a_missing_episode_with_a_long_name_is_added_without_it(
    #[case] usual: &str,
    #[case] season: i32,
    #[case] episode: Option<i32>,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let long = incompressible(5_000);
    let base = spawn_tmdb_naming(usual, &long);
    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    for _ in 0..2 {
        lib.scanner(&base).scan_all().await.expect("scan");
        assert_eq!(lib.virtual_episodes().await, vec![(1, 2), (1, 3), (2, 1)]);
        let row = lib
            .row(lib.provider_id(season, episode))
            .await
            .expect(usual);
        let stored = (lib.db.backend() == Backend::Sqlite).then_some(long.as_str());
        assert_eq!(row.name.as_deref(), stored);
    }
}

#[tokio::test]
async fn opted_in_series_gains_missing_and_unaired_episodes_and_loses_them_when_turned_off() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    lib.scanner(&base).scan_all().await.expect("scan");

    // Episode 1 is on disk; 2 aired and is missing; 3 and season 2's
    // episode 1 have not aired.
    assert_eq!(lib.virtual_episodes().await, vec![(1, 2), (1, 3), (2, 1)]);

    let missing = lib.row(lib.provider_id(1, Some(2))).await.expect("S01E02");
    assert!(missing.is_virtual_item && missing.path.is_none());
    assert_eq!(missing.name.as_deref(), Some("Two"));
    assert_eq!(missing.overview.as_deref(), Some("Second."));
    assert_eq!(parent(&missing), Some(lib.season_1_id()));
    let ids = lib
        .persistence
        .provider_ids_for_items(&[lib.provider_id(1, Some(2))])
        .await
        .expect("ids");
    assert!(
        ids.values()
            .flatten()
            .any(|(p, v)| p.eq_ignore_ascii_case("Tmdb") && v == "63057"),
        "{ids:?}"
    );

    // Season 2 has nothing on disk: a virtual season holds its episode.
    let season_2 = lib.row(lib.provider_id(2, None)).await.expect("season 2");
    assert!(season_2.is_virtual_item);
    assert_eq!(season_2.index_number, Some(2));
    let next = lib.row(lib.provider_id(2, Some(1))).await.expect("S02E01");
    assert_eq!(parent(&next), Some(lib.provider_id(2, None)));

    // Both options off: the next refresh removes what it created.
    lib.set(settings(false, false, &[lib.folder_id.as_str()]));
    lib.scanner(&base).scan_all().await.expect("rescan");
    assert_eq!(lib.virtual_episodes().await, Vec::<(i64, i64)>::new());
    assert!(
        lib.row(lib.provider_id(2, None)).await.is_none(),
        "empty virtual season goes"
    );
    assert!(lib.row(lib.series_id()).await.is_some());
}

#[tokio::test]
async fn a_library_not_opted_in_gets_no_virtual_episodes() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.set(settings(true, true, &[]));
    lib.scanner(&base).scan_all().await.expect("scan");
    assert_eq!(lib.virtual_episodes().await, Vec::<(i64, i64)>::new());
}

#[tokio::test]
async fn only_unaired_episodes_when_missing_import_is_off() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.set(settings(true, false, &[lib.folder_id.as_str()]));
    lib.scanner(&base).scan_all().await.expect("scan");
    assert_eq!(lib.virtual_episodes().await, vec![(1, 3), (2, 1)]);
}

#[tokio::test]
async fn a_series_refresh_runs_the_provider_too() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.scanner(&base).scan_all().await.expect("scan");
    assert_eq!(lib.virtual_episodes().await, Vec::<(i64, i64)>::new());
    // The series' own refresh is a path-scoped scan (its closing passes are
    // the touched ones).
    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    lib.scanner(&base)
        .scan_paths(&[tmp
            .path()
            .join("tv")
            .join("Show")
            .to_string_lossy()
            .into_owned()])
        .await
        .expect("series refresh");
    assert_eq!(lib.virtual_episodes().await, vec![(1, 2), (1, 3), (2, 1)]);
}

/// A file arriving for a placeholder supersedes it: the next refresh removes
/// the virtual episode (`GetExistingEpisodes`, "a physical episode now
/// exists for this slot") and creates no other.
#[tokio::test]
async fn a_file_arriving_for_a_placeholder_replaces_it() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    lib.scanner(&base).scan_all().await.expect("scan");
    assert!(lib.virtual_episodes().await.contains(&(1, 2)));
    std::fs::write(
        tmp.path()
            .join("tv")
            .join("Show")
            .join("Season 1")
            .join("Show S01E02.mkv"),
        b"0123456789",
    )
    .expect("write");
    lib.scanner(&base).scan_all().await.expect("rescan");
    assert_eq!(lib.virtual_episodes().await, vec![(1, 3), (2, 1)]);
    assert!(lib.row(lib.provider_id(1, Some(2))).await.is_none());
}

/// A loose file for a placeholder season's number makes that season real.
/// The scan takes the provider's season for the file's episodes
/// (`CreateSeasonsAsync` reuses the season of the number and turns it
/// non-virtual), the placeholder the file replaces goes, and the season stays,
/// path-less, with its real episode: the empty-season removal keys on the
/// path, not the flag (gl-1593).
#[tokio::test]
async fn a_loose_file_makes_a_placeholder_season_real() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    lib.scanner(&base).scan_all().await.expect("scan");
    let season = lib.provider_id(2, None);
    assert!(
        lib.row(season)
            .await
            .expect("placeholder season")
            .is_virtual_item
    );
    std::fs::write(
        tmp.path().join("tv").join("Show").join("Show S02E01.mkv"),
        b"0123456789",
    )
    .expect("write");

    lib.scanner(&base).scan_all().await.expect("rescan");
    let row = lib.row(season).await.expect("the season stays");
    assert!(!row.is_virtual_item, "real episodes make it real");
    assert_eq!(row.path, None, "still path-less");
    assert_eq!(lib.virtual_episodes().await, vec![(1, 2), (1, 3)]);
    // A rescan keeps it as it is.
    lib.scanner(&base).scan_all().await.expect("again");
    assert!(
        lib.row(season)
            .await
            .is_some_and(|row| !row.is_virtual_item)
    );
}

/// The "Refresh upcoming and missing episodes (TheMovieDb)" task refreshes a
/// series that has not ended by its path: one scanned before the options
/// were on gains its virtual episodes from the task alone.
#[tokio::test]
async fn the_upcoming_episodes_task_refreshes_a_continuing_series() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.scanner(&base).scan_all().await.expect("scan");
    assert_eq!(lib.virtual_episodes().await, Vec::<(i64, i64)>::new());

    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    let task = TmdbUpcomingEpisodesTask::new(lib.tmdb(&base), Arc::new(lib.library(&base)));
    task.execute(&TaskProgress::default()).await.expect("run");

    assert_eq!(lib.virtual_episodes().await, vec![(1, 2), (1, 3), (2, 1)]);
}

/// A path-less season left with only missing episodes (gl-1621): season 1's
/// one file sits loose in the series folder, beside the placeholders TMDb's
/// other episodes get, and then goes. The scan keeps the season for the
/// placeholders it still holds, and it stays non-virtual, as upstream's plain
/// scan leaves it: `SaveIsVirtualItem` runs only past
/// `UpdateMetadataFromChildren`'s `isFullRefresh || updateType > None`
/// (`SeasonMetadataService.cs:94-103`). Returns the season and the file.
async fn season_left_with_only_missing_episodes(
    lib: &Library,
    base: &str,
) -> (Uuid, std::path::PathBuf) {
    let show = lib.tmp.join("tv").join("Show");
    std::fs::remove_dir_all(show.join("Season 1")).expect("rm season folder");
    let file = show.join("Show S01E01.mkv");
    std::fs::write(&file, b"0123456789").expect("write");
    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    lib.scanner(base).scan_all().await.expect("scan");
    let seasons = lib
        .items
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Season],
            index_number: Some(1),
            ..Default::default()
        })
        .await
        .expect("seasons");
    let [season] = seasons.as_slice() else {
        panic!("one season 1: {seasons:?}");
    };
    let season = Uuid::parse_str(&season.id).expect("season id");
    let before = lib.row(season).await.expect("season 1");
    assert!(
        before.path.is_none() && !before.is_virtual_item,
        "{before:?}"
    );
    assert_eq!(lib.virtual_episodes().await, vec![(1, 2), (1, 3), (2, 1)]);

    std::fs::remove_file(&file).expect("rm file");
    lib.scanner(base).scan_all().await.expect("rescan");
    let kept = lib.row(season).await.expect("kept for its placeholders");
    assert!(!kept.is_virtual_item, "a scan leaves the flag");
    assert_eq!(
        lib.virtual_episodes().await,
        vec![(1, 1), (1, 2), (1, 3), (2, 1)]
    );
    (season, file)
}

/// The refresh of a path-less season, which no scan plans: the provider
/// manager's.
fn providers(lib: &Library, base: &str) -> LocalProviderManager {
    LocalProviderManager::new(Vec::new())
        .with_remote_images(lib.tmdb(base), Arc::clone(&lib.items))
        .with_image_store(lib.persistence.clone(), lib.tmp.join("metadata"))
        .with_virtual_folders(Arc::clone(&lib.vf))
}

/// The season's full refresh makes it virtual (`SaveIsVirtualItem`,
/// `SeasonMetadataService.cs:105-115`: no path, every episode path-less); a
/// plain refresh of the refreshed season does not open the gate. Scans keep
/// it virtual until a file for it makes it real again.
#[tokio::test]
async fn a_full_refresh_makes_a_season_left_with_only_missing_episodes_virtual() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    let (season, file) = season_left_with_only_missing_episodes(&lib, &base).await;
    let providers = providers(&lib, &base);
    providers
        .refresh_full_item(season, &MetadataRefreshOptions::default())
        .await
        .expect("default refresh");
    assert!(
        !lib.row(season).await.expect("season").is_virtual_item,
        "a plain refresh does not open the gate"
    );
    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::None,
        ..MetadataRefreshOptions::default()
    };
    providers
        .refresh_full_item(season, &full)
        .await
        .expect("full refresh");
    let refreshed = lib.row(season).await.expect("season");
    assert!(refreshed.is_virtual_item, "{refreshed:?}");
    lib.scanner(&base).scan_all().await.expect("scan again");
    assert!(lib.row(season).await.expect("season").is_virtual_item);

    std::fs::write(&file, b"0123456789").expect("the file returns");
    lib.scanner(&base)
        .scan_all()
        .await
        .expect("scan with the file");
    assert!(!lib.row(season).await.expect("season").is_virtual_item);
}

/// The gate's other half: a plain refresh that registers a new local image
/// (`season01-poster.jpg` in the series folder, `ValidateImages` before
/// `BeforeSave`) has `updateType > None`, and the flag is set whatever the
/// lock (`SeasonMetadataService.UpdateMetadataFromChildren` calls
/// `SaveIsVirtualItem` past the base's `IsLocked` return).
#[tokio::test]
async fn a_refresh_that_finds_new_season_art_makes_a_locked_season_virtual() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    let (season, _) = season_left_with_only_missing_episodes(&lib, &base).await;
    let mut row = lib.row(season).await.expect("season");
    row.is_locked = true;
    lib.persistence.save_items(&[row]).await.expect("lock");
    std::fs::write(
        tmp.path()
            .join("tv")
            .join("Show")
            .join("season01-poster.jpg"),
        b"0123456789",
    )
    .expect("write art");

    providers(&lib, &base)
        .refresh_full_item(season, &MetadataRefreshOptions::default())
        .await
        .expect("default refresh");
    let refreshed = lib.row(season).await.expect("season");
    assert!(
        refreshed.is_locked && refreshed.is_virtual_item,
        "{refreshed:?}"
    );
}

/// A library scan ends each series' refresh with its path-less children
/// (`Series.RefreshAllMetadata`, gl-1957): the unaired episode the TMDb
/// provider just made takes its first refresh through the provider manager,
/// while the episode that aired in 2011 is left out of a plain refresh, as
/// upstream leaves a missing episode aired over 30 days ago
/// (`Series.cs:386-392`).
#[tokio::test]
async fn a_library_scan_refreshes_the_unaired_episodes_and_not_the_long_missing_ones() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    lib.scanner_with_providers(&base)
        .scan_all()
        .await
        .expect("scan");

    let unaired = lib.row(lib.provider_id(1, Some(3))).await.expect("S01E03");
    assert!(unaired.date_last_refreshed.is_some(), "{unaired:?}");
    let aired = lib.row(lib.provider_id(1, Some(2))).await.expect("S01E02");
    assert!(aired.date_last_refreshed.is_none(), "{aired:?}");
}

/// A series' full refresh (`POST /Items/{seriesId}/Refresh` with "Search for
/// missing metadata" or "Replace all metadata", gl-1957) refreshes every
/// season and every missing episode of it, path-less ones included: the
/// season left with only placeholders becomes virtual (its own refresh's
/// `SaveIsVirtualItem`), and the episode that aired in 2011 takes its first
/// refresh (TheMovieDb's episode provider answers nothing for a missing
/// episode, `TmdbEpisodeProvider.cs:87-90`, so only its stamp shows it).
#[tokio::test]
async fn a_series_full_refresh_refreshes_its_path_less_season_and_missing_episodes() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    let (season, _) = season_left_with_only_missing_episodes(&lib, &base).await;
    let library = FerrofinLibraryManager::new(
        Arc::clone(&lib.items),
        Arc::new(FerrofinItemCountService::new(lib.db.clone())),
        lib.persistence.clone(),
        Arc::new(FerrofinPeopleRepository::new(lib.db.clone())),
    )
    .with_virtual_folders(Arc::clone(&lib.vf))
    .with_scanner(Arc::new(lib.scanner_with_providers(&base)));
    let series = lib.row(lib.series_id()).await.expect("series");
    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::None,
        ..MetadataRefreshOptions::default()
    };
    library
        .refresh_full_item(&series, &full)
        .await
        .expect("series refresh");

    let refreshed = lib.row(season).await.expect("season 1");
    assert!(refreshed.is_virtual_item, "{refreshed:?}");
    let missing = lib.row(lib.provider_id(1, Some(2))).await.expect("S01E02");
    assert!(missing.date_last_refreshed.is_some(), "{missing:?}");
}

/// An Identify of the series hands its path-less children the chosen result
/// as the series' (`ApplySearchResult`), never as their own ids, which only
/// the identified item takes (`ItemLookupController.ApplySearchCriteria`): a
/// locked season, which runs no provider, keeps the ids it had, and a
/// missing episode, whose own ids `ApplySearchResult` clears, keeps only what
/// its providers answer (TheMovieDb's answers nothing for it).
#[tokio::test]
async fn a_series_identify_gives_its_path_less_children_no_ids_of_its_own() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    let (season, _) = season_left_with_only_missing_episodes(&lib, &base).await;
    let mut row = lib.row(season).await.expect("season");
    row.is_locked = true;
    lib.persistence.save_items(&[row]).await.expect("lock");
    let persistence = &lib.persistence;
    let ids = |id: Uuid| async move {
        persistence
            .provider_ids_for_items(&[id])
            .await
            .expect("ids")
            .remove(&id)
            .unwrap_or_default()
    };
    let before = ids(season).await;
    let missing = lib.provider_id(1, Some(2));
    assert_eq!(
        ids(missing).await,
        [("Tmdb".to_owned(), "63057".to_owned())]
    );
    let library = FerrofinLibraryManager::new(
        Arc::clone(&lib.items),
        Arc::new(FerrofinItemCountService::new(lib.db.clone())),
        lib.persistence.clone(),
        Arc::new(FerrofinPeopleRepository::new(lib.db.clone())),
    )
    .with_virtual_folders(Arc::clone(&lib.vf))
    .with_scanner(Arc::new(lib.scanner_with_providers(&base)));
    let series = lib.row(lib.series_id()).await.expect("series");
    let identify = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::None,
        replace_all_metadata: true,
        search_result: Some(ferrofin_model::providers::RemoteSearchResult {
            name: Some("Show".to_owned()),
            provider_ids: Some(FromIterator::from_iter([(
                "Tmdb".to_owned(),
                "1399".to_owned(),
            )])),
            ..Default::default()
        }),
        ..MetadataRefreshOptions::default()
    };
    library
        .refresh_full_item(&series, &identify)
        .await
        .expect("identify");

    assert_eq!(ids(season).await, before);
    assert_eq!(ids(missing).await, Vec::new());
}

/// A refresh below the series (the library monitor's for a new file in its
/// season folder) carries the series for context only, and refreshes none of
/// its path-less children; the series' own refresh does.
#[tokio::test]
async fn only_the_series_own_refresh_refreshes_its_path_less_children() {
    let tmp = tempfile::tempdir().expect("tmp");
    let lib = Library::new(tmp.path()).await;
    let base = spawn_tmdb();
    lib.set(settings(true, true, &[lib.folder_id.as_str()]));
    lib.scanner(&base).scan_all().await.expect("scan");
    let unaired = lib.provider_id(1, Some(3));
    let refreshed = || async { lib.row(unaired).await.expect("S01E03").date_last_refreshed };
    assert_eq!(refreshed().await, None);

    let show = tmp.path().join("tv").join("Show");
    let file = show.join("Season 1").join("Show S01E01.mkv");
    lib.scanner_with_providers(&base)
        .scan_paths(&[file.to_string_lossy().into_owned()])
        .await
        .expect("the file's refresh");
    assert_eq!(refreshed().await, None);

    lib.scanner_with_providers(&base)
        .scan_paths(&[show.to_string_lossy().into_owned()])
        .await
        .expect("the series' refresh");
    assert!(refreshed().await.is_some());
}
