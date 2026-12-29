//! A folder's refresh served inside a running library scan (gl-1814).
//!
//! The scan planned the folder's items before the refresh ran, so what it
//! holds about them is out of date the moment the refresh finds a file gone
//! or a new one. These tests run the refresh at every point the scan serves
//! one, over the real scanner, repositories and SQLite schema, with files
//! added and removed just before it, and check that the rows are the ones a
//! plain scan leaves: none lost, none doubled, none for a file that is gone.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id};
use ferrofin_core::{
    FerrofinChapterRepository, FerrofinItemPersistenceService, FerrofinItemRepository,
    FerrofinMediaStreamRepository, FerrofinVirtualFolderManager, LaneRefresh, LibraryScanner,
    PriorityLane, ScanCancel, ScanOutcome, ScanPasses, ScanRun,
};
use ferrofin_db::test_support::test_db;
use ferrofin_db::{Database, sql};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities::{CollectionTypeOptions, Video3DFormat};
use ferrofin_model::entities_media::MediaStream;
use ferrofin_model::providers::RemoteSearchResult;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{ScanTarget, VirtualFolderManager};
use ferrofin_traits::media_encoding::{MediaEncoder, MediaInfoRequest};
use ferrofin_traits::persistence::ItemRepository;
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
use uuid::Uuid;

/// The files under `root` before a refresh.
const BEFORE: &[&str] = &[
    "tv/Alpha/Season 01/Alpha S01E01.mkv",
    "tv/Bravo/Bravo S02E01.mkv",
    "tv/Bravo/Season 01/Bravo S01E01 - 1080p.mkv",
    "tv/Bravo/Season 01/Bravo S01E01 - 720p.mkv",
    "tv/Bravo/Season 01/Bravo S01E02.mkv",
    "tv/Bravo/Season 01/Bravo S01E03.mkv",
    "tv/Bravo/trailers/Teaser.mkv",
    "tv/Charlie/Season 01/Charlie S01E01.mkv",
    "music/Artist/Album/01 - One.mp3",
    "music/Artist/Album/02 - Two.mp3",
    "music/Artist/Album/Mix.m3u",
    "music/Other/Record/01 - Three.mp3",
    "music/Other/Record/Mix.m3u",
];

/// What changes inside a refreshed folder just before its refresh runs.
struct Change {
    removed: &'static [&'static str],
    added: &'static [&'static str],
}

/// A season folder: an episode gone, one version of another gone, a new
/// episode, and a second version of a third.
const IN_THE_SEASON: Change = Change {
    removed: &[
        "tv/Bravo/Season 01/Bravo S01E01 - 720p.mkv",
        "tv/Bravo/Season 01/Bravo S01E02.mkv",
    ],
    added: &[
        "tv/Bravo/Season 01/Bravo S01E03 - 720p.mkv",
        "tv/Bravo/Season 01/Bravo S01E04.mkv",
    ],
};

/// The whole show: that, plus the loose episode a season with no folder
/// stands for, another season's in its place, and its trailer.
const IN_THE_SHOW: Change = Change {
    removed: &[
        "tv/Bravo/Bravo S02E01.mkv",
        "tv/Bravo/Season 01/Bravo S01E01 - 720p.mkv",
        "tv/Bravo/Season 01/Bravo S01E02.mkv",
        "tv/Bravo/trailers/Teaser.mkv",
    ],
    added: &[
        "tv/Bravo/Bravo S03E01.mkv",
        "tv/Bravo/Season 01/Bravo S01E03 - 720p.mkv",
        "tv/Bravo/Season 01/Bravo S01E04.mkv",
        "tv/Bravo/trailers/Second.mkv",
    ],
};

/// An album: a track gone, a new one. Its playlist keeps the other album's
/// track, though a first scan has not stored it yet when the refresh reads
/// the playlist.
const IN_THE_ALBUM: Change = Change {
    removed: &["music/Artist/Album/02 - Two.mp3"],
    added: &["music/Artist/Album/03 - Four.mp3"],
};

/// Each album's playlist names its own tracks and one of the other album's,
/// so whichever album the file system lists first, its playlist names a track
/// the scan stores later.
const PLAYLISTS: &[(&str, &str)] = &[
    (
        "music/Artist/Album/Mix.m3u",
        "01 - One.mp3\n02 - Two.mp3\n../../Other/Record/01 - Three.mp3\n",
    ),
    (
        "music/Other/Record/Mix.m3u",
        "../../Artist/Album/01 - One.mp3\n01 - Three.mp3\n",
    ),
];

/// Lays [`BEFORE`] out afresh under `root`.
fn lay_out(root: &Path) {
    for library in ["tv", "music"] {
        let _ = std::fs::remove_dir_all(root.join(library));
    }
    for file in BEFORE {
        write(root, file);
    }
}

fn write(root: &Path, file: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().expect("dir")).expect("mkdir");
    let content = PLAYLISTS
        .iter()
        .find(|(playlist, _)| *playlist == file)
        .map_or("0123456789", |(_, entries)| entries);
    std::fs::write(path, content).expect("write");
}

impl Change {
    fn make(&self, root: &Path) {
        for file in self.removed {
            std::fs::remove_file(root.join(file)).expect("remove");
        }
        for file in self.added {
            write(root, file);
        }
    }
}

/// A scanner over a TV and a music library in `root`, on a new database,
/// which probes the files ahead of its walk.
async fn libraries(root: &Path) -> (Database, LibraryScanner) {
    let db = test_db().await;
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let views = root.join("views");
    let _ = std::fs::remove_dir_all(&views);
    let vf: Arc<dyn VirtualFolderManager> =
        Arc::new(FerrofinVirtualFolderManager::new(views).with_item_store(persistence.clone()));
    for (name, kind, path) in [
        ("Shows", CollectionTypeOptions::tvshows, "tv"),
        ("Music", CollectionTypeOptions::music, "music"),
    ] {
        vf.add_virtual_folder(
            name,
            Some(kind),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: root.join(path).to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("add library");
    }
    let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ItemTypeLookup::new()),
    ));
    let scanner = LibraryScanner::new(vf, Arc::new(FerrofinFileSystem::new()), persistence)
        .with_items(items)
        .with_probe(
            Arc::new(RunningTime),
            Arc::new(FerrofinMediaStreamRepository::new(db.clone())),
            Arc::new(FerrofinChapterRepository::new(db.clone())),
        )
        .with_progress_every(0);
    (db, scanner)
}

/// What is [`stored_in_part`] once both libraries were scanned, which must have
/// linked a playlist's members and a video's versions: a scan only logs a link
/// it could not write, so two scans that both failed to would compare as equal.
async fn stored(db: &Database) -> Vec<String> {
    let rows = stored_in_part(db).await;
    for (kind, what) in [(0, "playlist's members"), (2, "video's versions")] {
        assert!(
            rows.iter()
                .any(|row| row.starts_with("link ") && row.ends_with(&format!(" {kind}"))),
            "no {what} are linked"
        );
    }
    rows
}

fn without_gone_entries(row: String) -> String {
    let Some((item, Ok(mut data))) = row
        .split_once(" data=")
        .map(|(item, data)| (item, serde_json::from_str::<serde_json::Value>(data)))
    else {
        return row;
    };
    let gone = |entry: &serde_json::Value| !Path::new(entry["Path"].as_str().unwrap()).exists();
    let fields = data.as_object_mut().expect("an object");
    let missing = fields.get("FerrofinMissingEntries");
    if missing.is_some_and(|entries| entries.as_array().unwrap().iter().all(gone)) {
        fields.remove("FerrofinMissingEntries");
    }
    format!("{item} data={data}")
}

/// Every stored item with what ties it to the others, and every link. A
/// local version whose file is gone is left out: no scan removes its row, so
/// it stands wherever the walk stored it first. So is a playlist's entry whose
/// file is gone: only a playlist read since then remembers it (gl-2290).
async fn stored_in_part(db: &Database) -> Vec<String> {
    let rows: Vec<(String, Option<String>, bool)> = sql::query_as(
        r#"SELECT "Type" || ' ' || COALESCE("Path", '-') || ' ' || COALESCE("Name", '-')
                  || ' id=' || "Id" || ' parent=' || COALESCE("ParentId", '-')
                  || ' owner=' || COALESCE("OwnerId", '-')
                  || ' primary=' || COALESCE("PrimaryVersionId", '-')
                  || ' season=' || COALESCE("SeasonId", '-')
                  || ' series=' || COALESCE("SeriesId", '-')
                  || ' ticks=' || COALESCE(CAST("RunTimeTicks" AS TEXT), '-')
                  || ' virtual=' || CAST("IsVirtualItem" AS TEXT) || ' data=' || COALESCE("Data", '-'),
                  "Path", "PrimaryVersionId" IS NOT NULL
             FROM "BaseItems" ORDER BY "Path", "Id""#,
    )
    .fetch_all(db.pool())
    .await
    .expect("items");
    let mut rows: Vec<String> = rows
        .into_iter()
        .filter(|(_, path, version)| {
            !version || path.as_deref().is_some_and(|path| Path::new(path).exists())
        })
        .map(|(row, _, _)| without_gone_entries(row))
        .collect();
    let links: Vec<String> = sql::query_scalar(
        r#"SELECT 'link ' || "ParentId" || ' > ' || "ChildId" || ' ' || "ChildType"
             FROM "LinkedChildren" ORDER BY "ParentId", "SortOrder", "ChildId""#,
    )
    .fetch_all(db.pool())
    .await
    .expect("links");
    rows.extend(links);
    rows
}

/// A folder refresh as the item menu queues it.
fn folder_refresh(target: ScanTarget) -> LaneRefresh {
    LaneRefresh {
        target,
        options: MetadataRefreshOptions {
            is_automated: false,
            ..MetadataRefreshOptions::default()
        },
        ancestors: MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::None,
            image_refresh_mode: MetadataRefreshMode::None,
            ..MetadataRefreshOptions::default()
        },
        passes: ScanPasses::Touched,
        cancel: ScanCancel::new(),
        key: 1,
    }
}

/// An Identify → Apply on a folder, which refreshes it in full.
fn identify(target: ScanTarget) -> LaneRefresh {
    LaneRefresh {
        options: MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            image_refresh_mode: MetadataRefreshMode::FullRefresh,
            replace_all_metadata: true,
            search_result: Some(RemoteSearchResult::default()),
            is_automated: false,
            ..MetadataRefreshOptions::default()
        },
        ..folder_refresh(target)
    }
}

/// A lane that hands out the refreshes of `folders` one after another, the
/// first the `at`-th time the scan asks for one, after making `change`.
struct FolderAt<'a> {
    at: usize,
    asked: AtomicUsize,
    change: Box<dyn Fn() + Send + Sync + 'a>,
    folders: Mutex<VecDeque<LaneRefresh>>,
    /// Whether it hands the folders out with the item refreshes, as an
    /// Identify's folder is: wherever a scan asks at all.
    identify: bool,
    /// An item refresh, or an Identify, that arrives as the first folder's is
    /// handed out.
    item: Mutex<Option<LaneRefresh>>,
    /// An item edited over the API then.
    edited: Mutex<Option<Uuid>>,
    served: Mutex<Vec<(u64, Result<ScanOutcome, String>)>>,
}

impl<'a> FolderAt<'a> {
    fn new(at: usize, root: &Path, folders: &[&str], change: impl Fn() + Send + Sync + 'a) -> Self {
        let refreshes = folders.iter().map(|f| folder_refresh(target(root, f)));
        Self {
            at,
            asked: AtomicUsize::new(0),
            change: Box::new(change),
            folders: Mutex::new(refreshes.collect()),
            identify: false,
            item: Mutex::new(None),
            edited: Mutex::new(None),
            served: Mutex::new(Vec::new()),
        }
    }

    /// The same for an Identify of `folder`.
    fn identify(
        at: usize,
        root: &Path,
        folder: &str,
        change: impl Fn() + Send + Sync + 'a,
    ) -> Self {
        Self {
            identify: true,
            folders: Mutex::new([identify(target(root, folder))].into()),
            ..Self::new(at, root, &[], change)
        }
    }

    /// The first folder's refresh the `at`-th time it is called, the next one
    /// each time after.
    fn hand_out(&self) -> Option<LaneRefresh> {
        let asked = self.asked.fetch_add(1, Ordering::SeqCst);
        if asked < self.at {
            return None;
        }
        if asked == self.at {
            (self.change)();
        }
        self.folders.lock().expect("folders").pop_front()
    }

    fn served(&self) -> Vec<(u64, Result<ScanOutcome, String>)> {
        self.served.lock().expect("served").clone()
    }

    /// Whether the first folder's refresh was handed out.
    fn handed_out(&self) -> bool {
        self.asked.load(Ordering::SeqCst) > self.at
    }
}

impl PriorityLane for FolderAt<'_> {
    fn next(&self) -> Option<LaneRefresh> {
        if self.identify {
            return self.hand_out();
        }
        self.handed_out()
            .then(|| self.item.lock().expect("item").take())
            .flatten()
    }

    fn next_item(&self) -> Option<LaneRefresh> {
        let mut item = self.item.lock().expect("item");
        item.take_if(|refresh| self.handed_out() && matches!(refresh.target, ScanTarget::Items(_)))
    }

    fn next_folder(&self, _: &MetadataRefreshOptions) -> Option<LaneRefresh> {
        (!self.identify).then(|| self.hand_out()).flatten()
    }

    fn edited(&self) -> Vec<Uuid> {
        self.handed_out()
            .then(|| self.edited.lock().expect("edited").take())
            .flatten()
            .into_iter()
            .collect()
    }

    fn done(&self, refresh: LaneRefresh, outcome: &Result<ScanOutcome, ServiceError>) {
        let outcome = outcome.as_ref().copied().map_err(ToString::to_string);
        self.served
            .lock()
            .expect("served")
            .push((refresh.key, outcome));
    }
}

/// A library validation with `options`, serving `lane`.
async fn scan_with(
    scanner: &LibraryScanner,
    options: &MetadataRefreshOptions,
    lane: &dyn PriorityLane,
) -> ScanOutcome {
    let cancel = ScanCancel::new();
    scanner
        .scan_target(
            &ScanTarget::All,
            ScanRun::new(options, options, &cancel).with_lane(lane),
        )
        .await
        .expect("scan")
}

/// The refresh of `folder` under `root`: the artist's as `RefreshArtist`
/// runs it, any other folder's as its validation.
fn target(root: &Path, folder: &str) -> ScanTarget {
    let path = root.join(folder).to_string_lossy().into_owned();
    if folder == "music/Artist" {
        return ScanTarget::Artist {
            id: derive_item_id(BaseItemKind::MusicArtist, &path).expect("id"),
            folders: vec![path.clone()],
            path: Some(path),
        };
    }
    ScanTarget::Paths(vec![path])
}

/// Wherever in a scan the folder's refresh runs, the rows end as a plain
/// scan of the final files leaves them, and the next scan has nothing to do:
/// a file the refresh found gone is not stored again from the scan's older
/// plan, one it found stays, a version group keeps the refresh's members,
/// and a season with no folder goes and comes with its episode. So it does
/// after two refreshes that overlap.
#[rstest::rstest]
#[case::show_on_a_rescan(&["tv/Bravo"], IN_THE_SHOW, true)]
#[case::show_on_a_first_scan(&["tv/Bravo"], IN_THE_SHOW, false)]
#[case::season_on_a_first_scan(&["tv/Bravo/Season 01"], IN_THE_SEASON, false)]
#[case::season_and_then_its_show(&["tv/Bravo/Season 01", "tv/Bravo"], IN_THE_SHOW, true)]
#[case::location_on_a_rescan(&["tv"], IN_THE_SHOW, true)]
#[case::artist_on_a_first_scan(&["music/Artist"], IN_THE_ALBUM, false)]
#[case::album_on_a_rescan(&["music/Artist/Album"], IN_THE_ALBUM, true)]
#[case::album_on_a_first_scan(&["music/Artist/Album"], IN_THE_ALBUM, false)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_refreshed_anywhere_in_a_scan_ends_as_a_plain_scan_leaves_it(
    #[case] folders: &[&str],
    #[case] change: Change,
    #[case] scanned_before: bool,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root: PathBuf = tmp.path().canonicalize().expect("root");
    let options = MetadataRefreshOptions::default();
    let start = async || {
        lay_out(&root);
        let (db, scanner) = libraries(&root).await;
        if scanned_before {
            scanner.scan_all().await.expect("first scan");
        }
        (db, scanner)
    };

    // What a plain scan makes of the changed files.
    let (db, scanner) = start().await;
    change.make(&root);
    scanner.scan_all().await.expect("plain scan");
    let expected = stored(&db).await;

    for at in 0.. {
        let (db, scanner) = start().await;
        let lane = FolderAt::new(at, &root, folders, || change.make(&root));
        scan_with(&scanner, &options, &lane).await;
        let served = lane.served();
        if served.is_empty() {
            // Past the last point the scan asks at: before each item, one
            // at least for every file, and in its closing passes.
            assert!(at > BEFORE.len(), "asked only {at} times");
            break;
        }
        assert_eq!(served.len(), folders.len(), "at {at}: {served:?}");
        assert!(
            served.iter().all(|(_, end)| end.is_ok()),
            "at {at}: {served:?}"
        );
        assert_rows(at, &expected, &stored(&db).await);

        let quiet = scanner.scan_all().await.expect("next scan");
        assert_eq!(
            (quiet.created, quiet.removed, quiet.skipped),
            (0, 0, 0),
            "at {at}: {quiet:?}"
        );
        assert_rows(at, &expected, &stored(&db).await);
    }
}

/// The scan an Identify is served in.
#[derive(Debug, Clone, Copy)]
enum Serving {
    /// A library validation, which plans two libraries.
    Validation,
    /// "Search for missing metadata" on every library.
    FullRefresh,
    /// The refresh of the folder the identified one is in.
    ParentFolder,
    /// "Replace all metadata" with "Replace existing images" on every
    /// library. It replaces images, which an Identify served inside it keeps,
    /// so the scan does more than the Identify and cannot leave the folder to
    /// it: the scan must still finish the folder without re-storing the files
    /// the Identify found gone (gl-2294).
    ReplaceImages,
}

/// Wherever in a scan a folder's Identify is served, while the scan lists the
/// libraries and right before it removes what is gone too, the rows end as
/// the same scan of the final files leaves them, and the next scan has
/// nothing to do. The scan may be a library validation, a full refresh or
/// the refresh of a folder.
#[rstest::rstest]
#[case::show("tv/Bravo", IN_THE_SHOW)]
#[case::season("tv/Bravo/Season 01", IN_THE_SEASON)]
#[case::artist("music/Artist", IN_THE_ALBUM)]
#[case::album("music/Artist/Album", IN_THE_ALBUM)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_identified_anywhere_in_a_scan_ends_as_the_scan_alone_leaves_it(
    #[case] folder: &str,
    #[case] change: Change,
    #[values(
        Serving::Validation,
        Serving::FullRefresh,
        Serving::ParentFolder,
        Serving::ReplaceImages
    )]
    serving: Serving,
    #[values(false, true)] scanned_before: bool,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root: PathBuf = tmp.path().canonicalize().expect("root");
    let start = async || {
        lay_out(&root);
        let (db, scanner) = libraries(&root).await;
        if scanned_before {
            scanner.scan_all().await.expect("first scan");
        }
        (db, scanner)
    };
    let plain = MetadataRefreshOptions::default();
    let full = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        ..MetadataRefreshOptions::default()
    };
    let replace_images = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        image_refresh_mode: MetadataRefreshMode::FullRefresh,
        replace_all_metadata: true,
        replace_all_images: true,
        ..MetadataRefreshOptions::default()
    };
    let (options, scanned) = match serving {
        Serving::Validation => (&plain, ScanTarget::All),
        Serving::FullRefresh => (&full, ScanTarget::All),
        Serving::ParentFolder => {
            let parent = root.join(folder).parent().expect("parent").to_owned();
            let parent = parent.to_string_lossy().into_owned();
            (&plain, ScanTarget::Paths(vec![parent]))
        }
        Serving::ReplaceImages => (&replace_images, ScanTarget::All),
    };

    let (db, scanner) = start().await;
    change.make(&root);
    let cancel = ScanCancel::new();
    let run = ScanRun::new(options, options, &cancel);
    scanner.scan_target(&scanned, run).await.expect("alone");
    // One folder of a library never scanned holds no playlist, or no versions.
    let expected = if scanned_before || matches!(scanned, ScanTarget::All) {
        stored(&db).await
    } else {
        stored_in_part(&db).await
    };
    scanner.scan_all().await.expect("next scan");
    let settled = stored(&db).await;

    for at in 0.. {
        let (db, scanner) = start().await;
        let lane = FolderAt::identify(at, &root, folder, || change.make(&root));
        scanner
            .scan_target(&scanned, run.with_lane(&lane))
            .await
            .expect("scan");
        let served = lane.served();
        if served.is_empty() {
            assert!(at > 3, "asked only {at} times");
            break;
        }
        assert!(served[0].1.is_ok(), "at {at}: {served:?}");
        assert_rows(at, &expected, &stored_in_part(&db).await);

        scanner.scan_all().await.expect("next scan");
        assert_rows(at, &settled, &stored(&db).await);
    }
}

/// An Identify that arrives while another folder's refresh runs inside a scan
/// waits for that refresh, so that the scan can leave its folder to it too.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_identified_while_another_is_refreshed_inside_a_scan_ends_as_a_plain_scan_leaves_it()
 {
    let tmp = tempfile::tempdir().expect("tmp");
    let root: PathBuf = tmp.path().canonicalize().expect("root");
    let options = MetadataRefreshOptions::default();
    lay_out(&root);
    IN_THE_SHOW.make(&root);
    let (db, scanner) = libraries(&root).await;
    scanner.scan_all().await.expect("plain scan");
    let expected = stored(&db).await;

    for at in 0.. {
        lay_out(&root);
        let (db, scanner) = libraries(&root).await;
        scanner.scan_all().await.expect("first scan");
        let lane = FolderAt::new(at, &root, &["tv/Alpha"], || IN_THE_SHOW.make(&root));
        *lane.item.lock().expect("item") = Some(LaneRefresh {
            key: 2,
            ..identify(target(&root, "tv/Bravo"))
        });
        scan_with(&scanner, &options, &lane).await;
        let served = lane.served();
        if served.is_empty() {
            assert!(at > BEFORE.len(), "asked only {at} times");
            break;
        }
        assert_eq!(served.len(), 2, "at {at}: {served:?}");
        assert_rows(at, &expected, &stored(&db).await);
    }
}

/// Fails naming only the rows that differ.
fn assert_rows(at: usize, expected: &[String], got: &[String]) {
    let lost: Vec<_> = expected.iter().filter(|row| !got.contains(row)).collect();
    let extra: Vec<_> = got.iter().filter(|row| !expected.contains(row)).collect();
    assert!(
        lost.is_empty() && extra.is_empty() && expected.len() == got.len(),
        "refresh served at boundary {at}:\nmissing {lost:#?}\nunexpected {extra:#?}"
    );
}

/// A file item's refresh that arrives while a folder's runs inside a scan
/// does not wait for the folder: the folder's refresh serves it between two
/// of its own items.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_refresh_is_served_inside_a_folder_refresh() {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("root");
    lay_out(&root);
    let (_db, scanner) = libraries(&root).await;
    scanner.scan_all().await.expect("first scan");
    let lane = FolderAt::new(1, &root, &["tv/Bravo"], || {});
    let episode = root.join("tv/Alpha/Season 01/Alpha S01E01.mkv");
    *lane.item.lock().expect("item") = Some(LaneRefresh {
        key: 2,
        ..folder_refresh(ScanTarget::Items(vec![
            episode.to_string_lossy().into_owned(),
        ]))
    });
    scan_with(&scanner, &MetadataRefreshOptions::default(), &lane).await;
    let served: Vec<u64> = lane.served().iter().map(|(key, _)| *key).collect();
    assert_eq!(served, [2, 1], "the item finished first");
}

/// A folder refresh that stops half-way leaves its folder gone over by
/// nobody: the scan says it skipped something, and that library alone does not
/// count as scanned to its end. A scan leaves a folder to a refresh it serves
/// before one of its items, and to an Identify right after the last one too.
/// While it lists the libraries, and in its closing passes, it leaves nothing
/// to one and records both.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_refresh_that_did_not_finish_counts_as_skipped(
    #[values(false, true)] identify: bool,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("root");
    lay_out(&root);
    let (db, scanner) = libraries(&root).await;
    scanner.scan_all().await.expect("first scan");
    let recorded = || async {
        let names = sql::query_scalar::<String>(
            r#"SELECT b."Name" FROM "BaseItems" b JOIN "FerrofinMeta" m
                 ON m."Key" = 'library_scanned_by:' || b."Id" ORDER BY b."Name""#,
        );
        names.fetch_all(db.pool()).await.expect("recorded")
    };
    let both = ["Music", "Shows"];
    assert_eq!(recorded().await, both);
    let mut skipped = Vec::new();
    let items = loop {
        let at = skipped.len();
        sql::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" LIKE 'library_scanned_by:%'"#)
            .execute(db.writer())
            .await
            .expect("forget the scans");
        let lane = if identify {
            FolderAt::identify(at, &root, "tv/Bravo", || {})
        } else {
            FolderAt::new(at, &root, &["tv/Bravo"], || {})
        };
        lane.folders.lock().expect("folders")[0].cancel.cancel();
        let outcome = scan_with(&scanner, &MetadataRefreshOptions::default(), &lane).await;
        if lane.served().is_empty() {
            break outcome.unchanged;
        }
        assert!(!outcome.stopped, "the scan itself went on");
        let expected = if outcome.skipped == 0 {
            &both[..]
        } else {
            &["Music"]
        };
        assert_eq!(recorded().await, expected, "at {at}: {outcome:?}");
        skipped.push(outcome.skipped);
    };
    let first = skipped.iter().position(|n| *n > 0).expect("a walk");
    let mut expected = vec![0; skipped.len()];
    expected[first..][..items + usize::from(identify)].fill(1);
    assert_eq!(skipped, expected, "{items} items");
}

/// A scan stopped while it serves a folder's refresh lets that refresh end,
/// writes nothing of the folder after it, and leaves the rest to the next
/// scan, as any stopped scan does.
#[rstest::rstest]
#[case::show_on_a_rescan("tv/Bravo", IN_THE_SHOW, true)]
#[case::show_on_a_first_scan("tv/Bravo", IN_THE_SHOW, false)]
#[case::album_on_a_rescan("music/Artist/Album", IN_THE_ALBUM, true)]
#[case::album_on_a_first_scan("music/Artist/Album", IN_THE_ALBUM, false)]
#[case::other_album_on_a_first_scan("music/Other/Record", IN_THE_ALBUM, false)]
#[tokio::test(flavor = "multi_thread")]
async fn a_scan_stopped_while_it_serves_a_folder_loses_nothing(
    #[case] folder: &str,
    #[case] change: Change,
    #[case] scanned_before: bool,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root: PathBuf = tmp.path().canonicalize().expect("root");
    let options = MetadataRefreshOptions::default();
    let start = async || {
        lay_out(&root);
        let (db, scanner) = libraries(&root).await;
        if scanned_before {
            scanner.scan_all().await.expect("first scan");
        }
        (db, scanner)
    };
    let (db, scanner) = start().await;
    change.make(&root);
    scanner.scan_all().await.expect("plain scan");
    let expected = stored(&db).await;

    for at in 0.. {
        let (db, scanner) = start().await;
        let cancel = ScanCancel::new();
        let lane = FolderAt::new(at, &root, &[folder], || {
            change.make(&root);
            cancel.cancel();
        });
        let run = ScanRun::new(&options, &options, &cancel).with_lane(&lane);
        let outcome = scanner.scan_target(&ScanTarget::All, run).await;
        let served = lane.served();
        if served.is_empty() {
            assert!(at > BEFORE.len(), "asked only {at} times");
            break;
        }
        // One stopped in its last closing pass has nothing left to stop.
        assert!(
            outcome.expect("scan").stopped || at > BEFORE.len(),
            "at {at}"
        );
        assert!(served[0].1.is_ok(), "at {at}: {served:?}");
        scanner.scan_all().await.expect("next scan");
        assert_rows(at, &expected, &stored(&db).await);
    }
}

/// A folder's refresh that is stopped itself leaves what it did not reach to
/// the next scan, a playlist naming one of its tracks with it: neither it nor
/// the scan it runs in reads such a playlist short of the track. So whichever
/// album's refresh is stopped, before any of its items.
#[rstest::rstest]
#[case::the_playlists_own("music/Artist/Album")]
#[case::the_other("music/Other/Record")]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_refresh_stopped_anywhere_loses_no_member(#[case] folder: &str) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root: PathBuf = tmp.path().canonicalize().expect("root");
    let options = MetadataRefreshOptions::default();
    lay_out(&root);
    let (db, scanner) = libraries(&root).await;
    scanner.scan_all().await.expect("plain scan");
    let expected = stored(&db).await;

    for asks in 1.. {
        let (db, scanner) = libraries(&root).await;
        // Before the first item, when nothing is stored yet.
        let lane = FolderAt::new(0, &root, &[folder], || {});
        let cancel = lane.folders.lock().expect("folders")[0].cancel.clone();
        let lane = StopsRefresh {
            left: AtomicUsize::new(asks),
            cancel,
            lane,
        };
        let outcome = scan_with(&scanner, &options, &lane).await;
        assert!(!outcome.stopped, "the scan itself went on");
        let done = lane.left.load(Ordering::SeqCst) > 0;
        scanner.scan_all().await.expect("next scan");
        assert_rows(asks, &expected, &stored(&db).await);
        if done {
            assert!(asks > 3, "asked only {asks} times");
            break;
        }
    }
}

/// A [`FolderAt`] whose folder refresh is stopped the `left`-th time a
/// refresh is asked for once it was handed out.
struct StopsRefresh<'a> {
    left: AtomicUsize,
    cancel: ScanCancel,
    lane: FolderAt<'a>,
}

impl PriorityLane for StopsRefresh<'_> {
    fn next(&self) -> Option<LaneRefresh> {
        None
    }
    fn next_item(&self) -> Option<LaneRefresh> {
        if self.lane.handed_out() && self.lane.served().is_empty() {
            let left = self.left.load(Ordering::SeqCst);
            self.left.store(left.saturating_sub(1), Ordering::SeqCst);
            if left == 1 {
                self.cancel.cancel();
            }
        }
        None
    }
    fn next_folder(&self, options: &MetadataRefreshOptions) -> Option<LaneRefresh> {
        self.lane.next_folder(options)
    }
    fn done(&self, refresh: LaneRefresh, outcome: &Result<ScanOutcome, ServiceError>) {
        self.lane.done(refresh, outcome);
    }
}

/// A playlist file refreshed by itself anywhere in a first scan, while it
/// plans too, keeps the member the scan has yet to store: at the end of the
/// scan, or of the next one when the scan is stopped there.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn a_playlist_refreshed_anywhere_in_a_first_scan_keeps_every_member(
    #[values(0, 1)] playlist: usize,
    #[values(false, true)] stopped: bool,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root: PathBuf = tmp.path().canonicalize().expect("root");
    let options = MetadataRefreshOptions::default();
    lay_out(&root);
    let (db, scanner) = libraries(&root).await;
    scanner.scan_all().await.expect("plain scan");
    let expected = stored(&db).await;

    for at in 0.. {
        let (db, scanner) = libraries(&root).await;
        let cancel = ScanCancel::new();
        let path = root.join(PLAYLISTS[playlist].0);
        let lane = ItemAt {
            at,
            asked: AtomicUsize::new(0),
            refresh: Mutex::new(Some(folder_refresh(ScanTarget::Items(vec![
                path.to_string_lossy().into_owned(),
            ])))),
            stop: stopped.then(|| cancel.clone()),
        };
        let run = ScanRun::new(&options, &options, &cancel).with_lane(&lane);
        scanner
            .scan_target(&ScanTarget::All, run)
            .await
            .expect("scan");
        if lane.refresh.lock().expect("refresh").is_some() {
            assert!(at > BEFORE.len(), "asked only {at} times");
            break;
        }
        if stopped {
            scanner.scan_all().await.expect("next scan");
        }
        assert_rows(at, &expected, &stored(&db).await);
    }
}

/// A lane that hands out one item refresh the `at`-th time it is asked, and
/// may stop the scan with it.
struct ItemAt {
    at: usize,
    asked: AtomicUsize,
    refresh: Mutex<Option<LaneRefresh>>,
    stop: Option<ScanCancel>,
}

impl PriorityLane for ItemAt {
    fn next(&self) -> Option<LaneRefresh> {
        if self.asked.fetch_add(1, Ordering::SeqCst) < self.at {
            return None;
        }
        let refresh = self.refresh.lock().expect("refresh").take()?;
        if let Some(cancel) = &self.stop {
            cancel.cancel();
        }
        Some(refresh)
    }
    fn done(&self, _: LaneRefresh, outcome: &Result<ScanOutcome, ServiceError>) {
        assert!(outcome.is_ok(), "{outcome:?}");
    }
}

/// A probe that finds one thing: a running time.
struct RunningTime;

#[async_trait::async_trait]
impl MediaEncoder for RunningTime {
    fn encoder_path(&self) -> String {
        String::new()
    }
    fn probe_path(&self) -> String {
        String::new()
    }
    async fn set_ffmpeg_path(&self) -> Result<bool, ServiceError> {
        Ok(true)
    }
    async fn get_media_info(&self, _: &MediaInfoRequest) -> Result<MediaSourceInfo, ServiceError> {
        Ok(MediaSourceInfo {
            run_time_ticks: Some(30_000_000),
            ..MediaSourceInfo::default()
        })
    }
    async fn extract_audio_image(&self, _: &str, _: Option<i32>) -> Result<String, ServiceError> {
        unreachable!()
    }
    async fn extract_video_image(
        &self,
        _: &str,
        _: &str,
        _: &MediaSourceInfo,
        _: &MediaStream,
        _: Option<Video3DFormat>,
        _: Option<i64>,
    ) -> Result<String, ServiceError> {
        unreachable!()
    }
    fn get_input_argument(&self, input_file: &str, _: &MediaSourceInfo) -> String {
        input_file.to_owned()
    }
    fn get_time_parameter(&self, _: i64) -> String {
        String::new()
    }
    async fn convert_image(&self, _: &str, _: &str) -> Result<(), ServiceError> {
        unreachable!()
    }
}

/// An item edited over the API while a folder's refresh runs inside a scan
/// keeps the probe the scan owes its changed file: the edit reaches the scan
/// through the refresh, and is no refresh of the item.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_edited_during_a_folder_refresh_is_still_probed() {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("root");
    lay_out(&root);
    let (db, scanner) = libraries(&root).await;
    scanner.scan_all().await.expect("first scan");
    let file = root.join("tv/Charlie/Season 01/Charlie S01E01.mkv");
    let path = file.to_string_lossy().into_owned();
    let id = derive_item_id(BaseItemKind::Episode, &path).expect("id");
    // What the probe of the changed file replaces.
    sql::query(r#"UPDATE "BaseItems" SET "RunTimeTicks" = 1 WHERE "Path" = ?1"#)
        .bind(&path)
        .execute(db.writer())
        .await
        .expect("old running time");
    std::fs::File::options()
        .write(true)
        .open(&file)
        .and_then(|file| file.set_modified(SystemTime::now() + Duration::from_secs(60)))
        .expect("change the file");

    let lane = FolderAt::new(1, &root, &["tv/Bravo"], || {});
    *lane.edited.lock().expect("edited") = Some(id);
    scan_with(&scanner, &MetadataRefreshOptions::default(), &lane).await;
    assert!(lane.edited.lock().expect("edited").is_none(), "taken");
    let ticks: Option<i64> =
        sql::query_scalar(r#"SELECT "RunTimeTicks" FROM "BaseItems" WHERE "Path" = ?1"#)
            .bind(&path)
            .fetch_one(db.pool())
            .await
            .expect("running time");
    assert_eq!(ticks, Some(30_000_000));
}

/// Only a plain library scan serves a folder refresh: a scan that replaces
/// metadata still has the folder to replace, so the refresh waits for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_scan_that_replaces_metadata_never_takes_a_folder_refresh() {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("root");
    lay_out(&root);
    let (_db, scanner) = libraries(&root).await;
    let lane = FolderAt::new(0, &root, &["tv/Bravo"], || {});
    let replace_all = MetadataRefreshOptions {
        metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
        replace_all_metadata: true,
        ..MetadataRefreshOptions::default()
    };
    scan_with(&scanner, &replace_all, &lane).await;
    assert_eq!(lane.asked.load(Ordering::SeqCst), 0);
    assert_eq!(lane.served(), []);
}
