//! Playlists a library scan reads when the scan does not run to its end
//! (gl-2271).
//!
//! A playlist names tracks in other folders, which the scan may store after
//! the folder the playlist sits in. A scan that is stopped, or that dies with
//! the server, at any point must not leave a playlist read short of a track:
//! the next scan would find the file unchanged and never read it again. Nor
//! may the next scan read again one that was read whole: that would undo what
//! a user changed in between. The scanner is wired as the server wires it, with
//! the collages of the playlists drawn after the walk.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id};
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinVirtualFolderManager,
    LaneRefresh, LibraryScanner, PriorityLane, ScanCancel, ScanOutcome, ScanPasses, ScanRun,
};
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::test_db;
use ferrofin_db::test_support::writes::{allow_writes, refuse_writes};
use ferrofin_db::{Database, sql};
use ferrofin_drawing::{ImageCrateEncoder, ImageProcessor};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{ScanTarget, VirtualFolderManager};
use ferrofin_traits::persistence::ItemRepository;
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
use tokio::runtime::Handle;
use uuid::Uuid;

const ONE: &str = "Ann/First/01 - One.mp3";
const TWO: &str = "Ann/First/02 - Two.mp3";
const THREE: &str = "Bob/Second/01 - Three.mp3";
/// Added before a rescan, in a folder of its own.
const FOUR: &str = "Cat/Third/01 - Four.mp3";

/// Each playlist with the tracks it names, one of which sits in a folder
/// other than its own: whatever order the file system lists the folders in,
/// one playlist names a track stored after its folder.
const PLAYLISTS: &[(&str, &[&str])] = &[
    ("Ann/First/Mix.m3u", &[ONE, TWO, THREE]),
    ("Bob/Second/Mix.m3u", &[TWO, THREE, ONE]),
    ("Road Trip", &[THREE, ONE, TWO]),
];

/// The same playlists edited before a rescan: another order, a new track.
const EDITED: &[(&str, &[&str])] = &[
    ("Ann/First/Mix.m3u", &[FOUR, THREE, ONE]),
    ("Bob/Second/Mix.m3u", &[ONE, FOUR, TWO]),
    ("Road Trip", &[TWO, FOUR, ONE]),
];

/// Writes `playlists` under `media`, their files `age` old.
fn write_playlists(media: &Path, playlists: &[(&str, &[&str])], age: Duration) {
    for (playlist, tracks) in playlists {
        let tracks = tracks.iter().map(|track| media.join(track));
        let (file, content) = if *playlist == "Road Trip" {
            let items: Vec<String> = tracks
                .map(|t| format!("<PlaylistItem><Path>{}</Path></PlaylistItem>", t.display()))
                .collect();
            (
                format!("{playlist}/playlist.xml"),
                format!(
                    "<Item><PlaylistItems>{}</PlaylistItems></Item>",
                    items.concat()
                ),
            )
        } else {
            let lines: Vec<String> = tracks.map(|t| t.display().to_string()).collect();
            ((*playlist).to_owned(), lines.join("\n"))
        };
        let file = media.join(file);
        std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        std::fs::write(&file, content).expect("playlist");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("open")
            .set_modified(SystemTime::now() - age)
            .expect("touch");
    }
}

fn owned(tracks: &[&str]) -> Vec<String> {
    tracks.iter().map(|&track| track.to_owned()).collect()
}

struct Library {
    db: Database,
    scanner: LibraryScanner,
    media: PathBuf,
}

impl Library {
    /// A music library over the three tracks and [`PLAYLISTS`] in `root`, on
    /// a new database.
    async fn new(root: &Path) -> Self {
        let media = root.join("music");
        for dir in ["music", "views"] {
            let _ = std::fs::remove_dir_all(root.join(dir));
        }
        for track in [ONE, TWO, THREE] {
            let track = media.join(track);
            std::fs::create_dir_all(track.parent().expect("dir")).expect("mkdir");
            std::fs::write(track, b"").expect("track");
        }
        write_playlists(&media, PLAYLISTS, Duration::from_secs(3600));
        let db = test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(root.join("views"))
                .with_item_store(persistence.clone()),
        );
        vf.add_virtual_folder(
            "Music",
            Some(CollectionTypeOptions::music),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: media.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("add library");
        let scanner = LibraryScanner::new(vf, Arc::new(FerrofinFileSystem::new()), persistence)
            .with_items(items)
            .with_image_processor(Arc::new(ImageProcessor::new(
                Arc::new(ImageCrateEncoder::new()),
                root.join("cache"),
            )))
            .with_metadata_dir(root.join("metadata").join("library"));
        Self { db, scanner, media }
    }

    /// The tracks of `playlist`, in order, or `None` when it is not stored.
    async fn members(&self, playlist: &str) -> Option<Vec<String>> {
        let path = self.media.join(playlist).to_string_lossy().into_owned();
        let id = guid_to_db(derive_item_id(BaseItemKind::Playlist, &path).expect("id"));
        sql::query_scalar::<String>(r#"SELECT "Id" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&id)
            .fetch_optional(self.db.pool())
            .await
            .expect("row")?;
        let paths: Vec<String> = sql::query_scalar(
            r#"SELECT b."Path" FROM "LinkedChildren" l
               JOIN "BaseItems" b ON b."Id" = l."ChildId"
               WHERE l."ParentId" = ?1 ORDER BY l."SortOrder""#,
        )
        .bind(&id)
        .fetch_all(self.db.pool())
        .await
        .expect("members");
        let root = format!("{}/", self.media.display());
        Some(
            paths
                .iter()
                .map(|p| p.trim_start_matches(&root).to_owned())
                .collect(),
        )
    }

    /// What a user does to `playlist`: takes its first member out and turns
    /// the others round.
    async fn edit(&self, playlist: &str) -> Vec<String> {
        let path = self.media.join(playlist).to_string_lossy().into_owned();
        let id = guid_to_db(derive_item_id(BaseItemKind::Playlist, &path).expect("id"));
        for sql in [
            r#"DELETE FROM "LinkedChildren" WHERE "ParentId" = ?1 AND "SortOrder" = 0"#,
            r#"UPDATE "LinkedChildren" SET "SortOrder" = 100 - "SortOrder" WHERE "ParentId" = ?1"#,
        ] {
            sql::query(sql)
                .bind(&id)
                .execute(self.db.writer())
                .await
                .expect("edit");
        }
        self.members(playlist).await.expect("stored")
    }

    /// Scans every library, ending the scan as `how` says the `at`-th time it
    /// is between two items, or `inside` a stored one, about to save it.
    /// Whether it was there that often.
    async fn scan_until(&self, at: usize, how: End, inside: bool) -> bool {
        let cancel = ScanCancel::new();
        let lane = Ends {
            at,
            asked: AtomicUsize::new(0),
            how,
            inside,
            cancel: cancel.clone(),
        };
        let options = MetadataRefreshOptions::default();
        let run = ScanRun::new(&options, &options, &cancel).with_lane(&lane);
        let scan = self.scanner.scan_target(&ScanTarget::All, run);
        let scan = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(scan));
        let ended = scan.await;
        let asked = lane.asked.load(Ordering::SeqCst) > at;
        match (how, asked) {
            (End::Crash, true) => assert!(ended.is_err(), "at {at}: the scan went on"),
            _ => assert!(ended.expect("no crash").is_ok(), "at {at}"),
        }
        asked
    }
}

/// How a scan ends early.
#[derive(Debug, Clone, Copy)]
enum End {
    /// It is stopped.
    Stop,
    /// It goes no further, and none of what a stopped scan still does runs.
    Crash,
}

/// A lane with no refreshes that ends the scan the `at`-th time it is asked
/// for one, or, `inside` an item, whether the item was edited.
struct Ends {
    at: usize,
    asked: AtomicUsize,
    how: End,
    inside: bool,
    cancel: ScanCancel,
}

impl Ends {
    fn ask(&self, inside: bool) {
        if inside == self.inside && self.asked.fetch_add(1, Ordering::SeqCst) == self.at {
            match self.how {
                End::Stop => self.cancel.cancel(),
                End::Crash => panic!("the server went away"),
            }
        }
    }
}

impl PriorityLane for Ends {
    fn next(&self) -> Option<LaneRefresh> {
        self.ask(false);
        None
    }
    fn edited_since(&self, _: Uuid, _: u64) -> bool {
        self.ask(true);
        false
    }
    fn done(&self, _: LaneRefresh, _: &Result<ScanOutcome, ServiceError>) {}
}

/// Wherever a scan ends early, every playlist it read has all its members,
/// and the next scan leaves those as a user has edited them since and reads
/// the others whole: a new library's, and an old one's whose files changed.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn a_scan_that_ends_early_reads_each_playlist_whole_or_not_at_all(
    #[values(End::Stop, End::Crash)] how: End,
    #[values((false, false), (false, true), (true, true))] case: (bool, bool),
) {
    let (inside, scanned_before) = case;
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("root");
    for at in 0.. {
        let library = Library::new(&root).await;
        let mut files = PLAYLISTS;
        if scanned_before {
            library.scanner.scan_all().await.expect("first scan");
            let four = library.media.join(FOUR);
            std::fs::create_dir_all(four.parent().expect("dir")).expect("mkdir");
            std::fs::write(four, b"").expect("track");
            files = EDITED;
            write_playlists(&library.media, files, Duration::ZERO);
        }
        let asked = library.scan_until(at, how, inside).await;

        let mut expected = Vec::new();
        for ((playlist, before), (_, now)) in PLAYLISTS.iter().zip(files) {
            let members = library.members(playlist).await.unwrap_or_default();
            let now = owned(now);
            let unread = if scanned_before {
                owned(before)
            } else {
                Vec::new()
            };
            let read = members == now;
            assert!(
                read || members == unread,
                "at {at}: {playlist} was read short: {members:?}"
            );
            expected.push(if read {
                library.edit(playlist).await
            } else {
                now
            });
        }
        library.scanner.scan_all().await.expect("next scan");
        for ((playlist, _), expected) in PLAYLISTS.iter().zip(expected) {
            assert_eq!(
                library.members(playlist).await,
                Some(expected),
                "at {at}: {playlist} after the next scan"
            );
        }
        if !asked {
            // At each of the three playlists at least, and between items at
            // each of the three tracks too.
            assert!(at >= if inside { 3 } else { 6 }, "asked only {at} times");
            break;
        }
    }
}

/// A playlist whose members could not be written is read again by the next
/// scan, though its row is saved. It keeps no file of its library from being
/// deleted: that waits for rows, and its own is written.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn a_playlist_whose_members_were_not_written_is_read_again(
    #[values(false, true)] scanned_before: bool,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("root");
    let library = Library::new(&root).await;
    let mut files = PLAYLISTS;
    if scanned_before {
        library.scanner.scan_all().await.expect("first scan");
        files = EDITED;
        std::fs::create_dir_all(library.media.join("Cat/Third")).expect("mkdir");
        std::fs::write(library.media.join(FOUR), b"").expect("track");
        write_playlists(&library.media, files, Duration::ZERO);
        sql::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" LIKE 'library_scanned_by:%'"#)
            .execute(library.db.writer())
            .await
            .expect("forget the scan");
    }
    refuse_writes(&library.db, r#"INSERT ON "LinkedChildren""#, "TRUE").await;
    let scan = library.scanner.scan_all().await.expect("scan");
    assert_eq!(scan.skipped, files.len(), "each failure is counted");
    let recorded = r#"SELECT COUNT(*) FROM "FerrofinMeta" WHERE "Key" LIKE 'library_scanned_by:%'"#;
    let recorded = sql::query_scalar::<i64>(recorded).fetch_one(library.db.pool());
    assert_eq!(recorded.await.expect("count"), 1);
    allow_writes(&library.db).await;

    library.scanner.scan_all().await.expect("next scan");
    for (playlist, tracks) in files {
        assert_eq!(
            library.members(playlist).await.as_deref(),
            Some(owned(tracks).as_slice()),
            "{playlist}"
        );
    }
}

/// A lane that hands out the refresh of `playlist` the `at`-th time it is
/// asked, and edits the playlist as a user does once that refresh is done.
struct EditsAfterRefresh<'a> {
    library: &'a Library,
    playlist: &'a str,
    at: usize,
    asked: AtomicUsize,
    edited: Mutex<Option<Vec<String>>>,
}

impl PriorityLane for EditsAfterRefresh<'_> {
    fn next(&self) -> Option<LaneRefresh> {
        let path = self.library.media.join(self.playlist);
        (self.asked.fetch_add(1, Ordering::SeqCst) == self.at).then(|| LaneRefresh {
            target: ScanTarget::Items(vec![path.to_string_lossy().into_owned()]),
            options: MetadataRefreshOptions::default(),
            ancestors: MetadataRefreshOptions::default(),
            passes: ScanPasses::Touched,
            cancel: ScanCancel::new(),
            key: 1,
        })
    }
    fn done(&self, _: LaneRefresh, outcome: &Result<ScanOutcome, ServiceError>) {
        assert!(outcome.is_ok(), "{outcome:?}");
        let edit = self.library.edit(self.playlist);
        let edited = tokio::task::block_in_place(|| Handle::current().block_on(edit));
        *self.edited.lock().expect("edited") = Some(edited);
    }
}

/// A changed playlist refreshed anywhere in a scan, whose members are all
/// stored, is read by that refresh and not again by the scan: what a user
/// changes in it after the refresh stays.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_after_a_refresh_inside_a_scan_stays(
    #[values("Ann/First/Mix.m3u", "Road Trip")] playlist: &str,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("root");
    for at in 0.. {
        let library = Library::new(&root).await;
        library.scanner.scan_all().await.expect("first scan");
        let changed: Vec<(&str, &[&str])> = PLAYLISTS
            .iter()
            .map(|(playlist, tracks)| (*playlist, &tracks[1..]))
            .collect();
        write_playlists(&library.media, &changed, Duration::ZERO);
        let lane = EditsAfterRefresh {
            library: &library,
            playlist,
            at,
            asked: AtomicUsize::new(0),
            edited: Mutex::new(None),
        };
        let options = MetadataRefreshOptions::default();
        let cancel = ScanCancel::new();
        let run = ScanRun::new(&options, &options, &cancel).with_lane(&lane);
        library
            .scanner
            .scan_target(&ScanTarget::All, run)
            .await
            .expect("scan");
        let Some(edited) = lane.edited.into_inner().expect("edited") else {
            assert!(at > 6, "asked only {at} times");
            break;
        };
        assert_eq!(edited.len(), 1, "at {at}: the refresh read the playlist");
        assert_eq!(library.members(playlist).await, Some(edited), "at {at}");
    }
}

/// A full refresh of a playlist, asked for because it lacks a new track the
/// running scan has yet to store, is made at the end of that scan, or, when
/// the scan is stopped before, by the next one.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_left_to_a_scan_is_made_by_it_or_by_the_next(
    #[values(0, 2)] playlist: usize,
    #[values(false, true)] stopped: bool,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("root");
    let library = Library::new(&root).await;
    std::fs::remove_file(library.media.join(THREE)).expect("not there yet");
    library.scanner.scan_all().await.expect("first scan");
    let (playlist, tracks) = PLAYLISTS[playlist];
    let short: Vec<&str> = tracks.iter().copied().filter(|&t| t != THREE).collect();
    assert_eq!(library.members(playlist).await, Some(owned(&short)));
    std::fs::write(library.media.join(THREE), b"").expect("track");

    let cancel = ScanCancel::new();
    let path = library.media.join(playlist).to_string_lossy().into_owned();
    let lane = StopsAfter {
        refresh: Mutex::new(Some(LaneRefresh {
            target: ScanTarget::Items(vec![path]),
            options: MetadataRefreshOptions {
                metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
                ..MetadataRefreshOptions::default()
            },
            ancestors: MetadataRefreshOptions::default(),
            passes: ScanPasses::Touched,
            cancel: ScanCancel::new(),
            key: 1,
        })),
        cancel: stopped.then(|| cancel.clone()),
    };
    let options = MetadataRefreshOptions::default();
    let run = ScanRun::new(&options, &options, &cancel).with_lane(&lane);
    let scan = library.scanner.scan_target(&ScanTarget::All, run).await;
    assert_eq!(scan.expect("scan").stopped, stopped);

    if stopped {
        assert_eq!(library.members(playlist).await, Some(owned(&short)));
        library.scanner.scan_all().await.expect("next scan");
    }
    assert_eq!(library.members(playlist).await, Some(owned(tracks)));
}

/// A lane that hands out one refresh, and may stop the scan once it is done.
struct StopsAfter {
    refresh: Mutex<Option<LaneRefresh>>,
    cancel: Option<ScanCancel>,
}

impl PriorityLane for StopsAfter {
    fn next(&self) -> Option<LaneRefresh> {
        self.refresh.lock().expect("refresh").take()
    }
    fn done(&self, _: LaneRefresh, outcome: &Result<ScanOutcome, ServiceError>) {
        assert!(outcome.is_ok(), "{outcome:?}");
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
}
