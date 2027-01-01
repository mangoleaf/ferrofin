//! Cancelling a running scan (`POST /Library/Refresh` cancels the running
//! "Scan Media Library" task; the host's teardown stops it): the scan stops
//! cooperatively — between two items, between its closing passes, out of
//! a wait that comes before an item writes anything (its probe, its
//! provider requests), or out of its artwork fetches, the item then saved
//! with exactly the artwork on disk. An item is never left stamped as
//! refreshed without what its refresh owed (the streams or chapters its probe
//! measured, which an unchanged file would never have probed again): a cancel,
//! a crash or a kill that cuts one short leaves its row unstamped. A hung
//! ffprobe cannot keep a cancelled scan alive. The next scan picks up where it
//! stopped.
//!
//! The same stopping points serve the scan queue's priority lane: an item
//! refresh waiting there runs between two closing passes too, and an item
//! refresh runs none of the library-wide ones.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::ItemTypeLookup;
use ferrofin_core::{
    FerrofinChapterRepository, FerrofinItemPersistenceService, FerrofinItemRepository,
    FerrofinMediaStreamRepository, FerrofinVirtualFolderManager, LibraryScanner, ScanCancel,
    ScanOutcome, ScanProgress, ScanRun,
};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::MediaStreamInfoEntity;
use ferrofin_db::entities::playback::TrickplayInfoEntity;
use ferrofin_db::sql;
use ferrofin_db::test_support::test_db;
use ferrofin_db::test_support::writes::{record_writes, take_writes};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo, TrickplayScanBehavior};
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType, MediaStreamType, Video3DFormat};
use ferrofin_model::entities_media::{ChapterInfo, MediaStream};
use ferrofin_model::providers::RemoteImageInfo;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{ScanTarget, VirtualFolderManager};
use ferrofin_traits::media_encoding::{MediaEncoder, MediaInfoRequest};
use ferrofin_traits::persistence::{ItemRepository, MediaStreamQuery, MediaStreamRepository};
use ferrofin_traits::providers::{
    DynamicMetadataLookup, DynamicMetadataProvider, DynamicMetadataResult, MetadataRefreshMode,
    MetadataRefreshOptions,
};
use ferrofin_traits::trickplay::TrickplayManager;

/// An ffprobe stand-in that holds the FIRST probe it is asked for until
/// released (never, unless a test releases it: a hung ffprobe on a cold
/// NFS mount), reports when that probe has started, and when its wait was
/// dropped (the real probe's child is killed then, `kill_on_drop`).
struct HeldProbe {
    held: Mutex<Option<String>>,
    entered: tokio::sync::watch::Sender<bool>,
    release: tokio::sync::Semaphore,
    killed: Arc<tokio::sync::watch::Sender<bool>>,
}

impl HeldProbe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            held: Mutex::new(None),
            entered: tokio::sync::watch::Sender::new(false),
            release: tokio::sync::Semaphore::new(0),
            killed: Arc::new(tokio::sync::watch::Sender::new(false)),
        })
    }
}

/// Flags its probe as killed when dropped before it finished.
struct KillFlag(Arc<tokio::sync::watch::Sender<bool>>, bool);

impl Drop for KillFlag {
    fn drop(&mut self) {
        if !self.1 {
            self.0.send_replace(true);
        }
    }
}

#[async_trait]
impl MediaEncoder for HeldProbe {
    fn encoder_path(&self) -> String {
        "ffmpeg".to_owned()
    }
    fn probe_path(&self) -> String {
        "ffprobe".to_owned()
    }
    async fn set_ffmpeg_path(&self) -> Result<bool, ServiceError> {
        Ok(true)
    }
    async fn get_media_info(
        &self,
        request: &MediaInfoRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        let path = request.media_source.path.clone().unwrap_or_default();
        let first = {
            let mut held = self.held.lock().expect("lock");
            let first = held.is_none();
            held.get_or_insert(path);
            first
        };
        if first {
            let mut flag = KillFlag(Arc::clone(&self.killed), false);
            self.entered.send_replace(true);
            self.release.acquire().await.expect("open").forget();
            flag.1 = true;
        }
        Ok(MediaSourceInfo {
            run_time_ticks: Some(72_000_000_000),
            bitrate: Some(8_000_000),
            media_streams: vec![MediaStream {
                index: 0,
                stream_type: MediaStreamType::Video,
                codec: Some("h264".to_owned()),
                width: Some(1920),
                height: Some(1080),
                ..MediaStream::default()
            }],
            chapters: [0, 12_000_000_000, 24_000_000_000]
                .into_iter()
                .map(|start_position_ticks| ChapterInfo {
                    start_position_ticks,
                    name: Some("Chapter".to_owned()),
                    ..ChapterInfo::default()
                })
                .collect(),
            ..MediaSourceInfo::default()
        })
    }
    async fn extract_audio_image(
        &self,
        _path: &str,
        _image_stream_index: Option<i32>,
    ) -> Result<String, ServiceError> {
        unreachable!("no audio in this library")
    }
    async fn extract_video_image(
        &self,
        _input_file: &str,
        _container: &str,
        _media_source: &MediaSourceInfo,
        _video_stream: &MediaStream,
        _threed_format: Option<Video3DFormat>,
        _offset_ticks: Option<i64>,
    ) -> Result<String, ServiceError> {
        // A first scan grabs a frame for a video with no artwork (the
        // Screen Grabber); a real ffmpeg delivers one.
        let frame = std::env::temp_dir().join(format!(
            "ferrofin-test-frame-{}.jpg",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&frame, b"FRAME").map_err(ServiceError::backend_source)?;
        Ok(frame.to_string_lossy().into_owned())
    }
    fn get_input_argument(&self, input_file: &str, _media_source: &MediaSourceInfo) -> String {
        input_file.to_owned()
    }
    fn get_time_parameter(&self, _ticks: i64) -> String {
        String::new()
    }
    async fn convert_image(&self, _i: &str, _o: &str) -> Result<(), ServiceError> {
        Ok(())
    }
}

/// `(movie name, stamped as refreshed, media streams stored)` per movie row.
async fn movies(db: &Database) -> Vec<(String, bool, i64)> {
    sql::query_as(
        r#"SELECT b."Name", b."DateLastRefreshed" IS NOT NULL,
                  (SELECT COUNT(*) FROM "MediaStreamInfos" s WHERE s."ItemId" = b."Id")
           FROM "BaseItems" b WHERE b."Type" LIKE '%Movies.Movie' ORDER BY b."Name""#,
    )
    .fetch_all(db.pool())
    .await
    .expect("movies")
}

/// The chapter rows of the movie `name`.
async fn chapters(db: &Database, name: &str) -> i64 {
    sql::query_scalar(
        r#"SELECT COUNT(*) FROM "Chapters" c JOIN "BaseItems" b ON b."Id" = c."ItemId"
           WHERE b."Name" = ?1"#,
    )
    .bind(name)
    .fetch_one(db.pool())
    .await
    .expect("chapters")
}

/// The `DateLastRefreshed` of the movie `name`, `None` without a row.
async fn stamp(db: &Database, name: &str) -> Option<String> {
    sql::query_scalar(r#"SELECT "DateLastRefreshed" FROM "BaseItems" WHERE "Name" = ?1"#)
        .bind(name)
        .fetch_optional(db.pool())
        .await
        .expect("stamp")
        .flatten()
}

/// The stream store, cancelling `cancel` as it writes an item's streams: after
/// the item's row was saved, before its chapters.
struct CancelOnStreams {
    inner: FerrofinMediaStreamRepository,
    cancel: ScanCancel,
}

#[async_trait]
impl MediaStreamRepository for CancelOnStreams {
    async fn get_media_streams(
        &self,
        filter: &MediaStreamQuery,
    ) -> Result<Vec<MediaStreamInfoEntity>, ServiceError> {
        self.inner.get_media_streams(filter).await
    }
    async fn get_media_stream_languages(
        &self,
        stream_type: MediaStreamType,
    ) -> Result<Vec<String>, ServiceError> {
        self.inner.get_media_stream_languages(stream_type).await
    }
    async fn save_media_streams(
        &self,
        item_id: uuid::Uuid,
        streams: &[MediaStreamInfoEntity],
    ) -> Result<(), ServiceError> {
        self.cancel.cancel();
        self.inner.save_media_streams(item_id, streams).await
    }
}

/// The trickplay manager of a library that extracts during the scan, which
/// cancels `cancel` in its first refresh and then waits there (a new video's
/// refresh runs after its row was saved). Later refreshes have nothing to do.
struct CancelInTrickplay {
    cancel: Mutex<Option<ScanCancel>>,
}

#[async_trait]
impl TrickplayManager for CancelInTrickplay {
    async fn refresh_trickplay_data(
        &self,
        _item_id: uuid::Uuid,
        _replace: bool,
        _library_options: &LibraryOptions,
    ) -> Result<(), ServiceError> {
        let first = self.cancel.lock().expect("cancel").take();
        if let Some(cancel) = first {
            cancel.cancel();
            return std::future::pending().await;
        }
        Ok(())
    }
    async fn get_trickplay_resolutions(
        &self,
        _item_id: uuid::Uuid,
    ) -> Result<HashMap<i32, TrickplayInfoEntity>, ServiceError> {
        Ok(HashMap::new())
    }
    async fn get_trickplay_items(
        &self,
        _limit: i32,
        _offset: i32,
    ) -> Result<Vec<TrickplayInfoEntity>, ServiceError> {
        Ok(Vec::new())
    }
    async fn save_trickplay_info(&self, _info: &TrickplayInfoEntity) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn delete_trickplay_data(&self, _item_id: uuid::Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_hls_playlist(
        &self,
        _item_id: uuid::Uuid,
        _width: i32,
        _api_key: Option<&str>,
    ) -> Result<Option<String>, ServiceError> {
        Ok(None)
    }
    async fn get_trickplay_tile_path(
        &self,
        _item_id: uuid::Uuid,
        _width: i32,
        _index: i32,
    ) -> Result<Option<String>, ServiceError> {
        Ok(None)
    }
}

/// What a [`DetachedTrickplay`] refresh found as it started: the item,
/// whether it came by id (not handed the row), and the item's stored
/// `DateModified` and stream count.
type Seen = (uuid::Uuid, bool, Option<DateTime<Utc>>, usize);

/// The trickplay manager of a library that extracts during the scan with
/// NonBlocking timing. Each refresh records whether it came by id and the
/// item's stored `DateModified` and stream count as it starts, then waits
/// until it is dropped.
struct DetachedTrickplay {
    db: std::sync::OnceLock<Database>,
    seen: Mutex<Vec<Seen>>,
    started: tokio::sync::watch::Sender<usize>,
    dropped: tokio::sync::watch::Sender<usize>,
}

impl DetachedTrickplay {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            db: std::sync::OnceLock::new(),
            seen: Mutex::new(Vec::new()),
            started: tokio::sync::watch::Sender::new(0),
            dropped: tokio::sync::watch::Sender::new(0),
        })
    }

    async fn held(&self, item_id: uuid::Uuid, by_id: bool) -> Result<(), ServiceError> {
        // Counts once when dropped.
        let _dropped = std::mem::DropGuard::new(&self.dropped, |dropped| {
            dropped.send_modify(|n| *n += 1);
        });
        let db = self.db.get().expect("wired").clone();
        let row = FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()))
            .retrieve_item(item_id)
            .await?;
        let streams = FerrofinMediaStreamRepository::new(db)
            .get_media_streams(&MediaStreamQuery {
                item_id,
                ..MediaStreamQuery::default()
            })
            .await?;
        self.seen.lock().expect("seen").push((
            item_id,
            by_id,
            row.and_then(|row| row.date_modified),
            streams.len(),
        ));
        self.started.send_modify(|n| *n += 1);
        std::future::pending().await
    }
}

#[async_trait]
impl TrickplayManager for DetachedTrickplay {
    async fn refresh_trickplay_data(
        &self,
        item_id: uuid::Uuid,
        _replace: bool,
        _library_options: &LibraryOptions,
    ) -> Result<(), ServiceError> {
        self.held(item_id, true).await
    }
    async fn refresh_trickplay_for_media(
        &self,
        item_id: uuid::Uuid,
        _entity: &ferrofin_db::entities::base_items::BaseItemEntity,
        _streams: Option<&[MediaStreamInfoEntity]>,
        _replace: bool,
        _library_options: &LibraryOptions,
    ) -> Result<(), ServiceError> {
        self.held(item_id, false).await
    }
    async fn get_trickplay_resolutions(
        &self,
        _item_id: uuid::Uuid,
    ) -> Result<HashMap<i32, TrickplayInfoEntity>, ServiceError> {
        Ok(HashMap::new())
    }
    async fn get_trickplay_items(
        &self,
        _limit: i32,
        _offset: i32,
    ) -> Result<Vec<TrickplayInfoEntity>, ServiceError> {
        Ok(Vec::new())
    }
    async fn save_trickplay_info(&self, _info: &TrickplayInfoEntity) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn delete_trickplay_data(&self, _item_id: uuid::Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_hls_playlist(
        &self,
        _item_id: uuid::Uuid,
        _width: i32,
        _api_key: Option<&str>,
    ) -> Result<Option<String>, ServiceError> {
        Ok(None)
    }
    async fn get_trickplay_tile_path(
        &self,
        _item_id: uuid::Uuid,
        _width: i32,
        _index: i32,
    ) -> Result<Option<String>, ServiceError> {
        Ok(None)
    }
}

/// Where [`movie_library`]'s scanner cancels a scan of its own accord, or
/// where it detaches its trickplay refreshes.
#[derive(Clone, Copy)]
enum CancelAt<'a> {
    Nowhere,
    /// As it writes an item's streams ([`CancelOnStreams`]).
    Streams(&'a ScanCancel),
    /// In a new video's trickplay refresh ([`CancelInTrickplay`]).
    Trickplay(&'a ScanCancel),
    /// Nowhere; NonBlocking trickplay refreshes go to this manager.
    Detached(&'a Arc<DetachedTrickplay>),
}

/// A movie library of three titles on a fresh database, scanned by a
/// scanner whose probe is `probe` (one probe at a time) and whose plugin
/// artwork sources are `art`, cancelling at `cancel_at`.
async fn movie_library(
    root: &Path,
    probe: &Arc<HeldProbe>,
    art: Vec<Arc<dyn DynamicMetadataProvider>>,
    cancel_at: CancelAt<'_>,
) -> (Database, Arc<LibraryScanner>) {
    let media = root.join("movies");
    for name in ["Alien (1979)", "Blade Runner (1982)", "Heat (1995)"] {
        let file = media.join(name).join(format!("{name}.mkv"));
        std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        std::fs::write(&file, b"0123456789").expect("write");
    }
    let db = test_db().await;
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let vf: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(root.join("views")).with_item_store(persistence.clone()),
    );
    vf.add_virtual_folder(
        "Movies",
        Some(CollectionTypeOptions::movies),
        &LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            extract_trickplay_images_during_library_scan: matches!(
                cancel_at,
                CancelAt::Trickplay(_) | CancelAt::Detached(_)
            ),
            ..LibraryOptions::default()
        },
    )
    .await
    .expect("add library");
    let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ItemTypeLookup::new()),
    ));
    let streams = FerrofinMediaStreamRepository::new(db.clone());
    let streams: Arc<dyn MediaStreamRepository> = match cancel_at {
        CancelAt::Streams(cancel) => Arc::new(CancelOnStreams {
            inner: streams,
            cancel: cancel.clone(),
        }),
        _ => Arc::new(streams),
    };
    let mut scanner = LibraryScanner::new(vf, Arc::new(FerrofinFileSystem::new()), persistence)
        .with_items(items)
        .with_probe(
            Arc::clone(probe) as Arc<dyn MediaEncoder>,
            streams,
            Arc::new(FerrofinChapterRepository::new(db.clone())),
        )
        // One probe at a time, so no later movie's is already done.
        .with_probe_concurrency(1)
        .with_progress_every(0)
        .with_metadata_dir(root.join("metadata/library"))
        .with_dynamic_providers(art);
    match cancel_at {
        CancelAt::Trickplay(cancel) => {
            let manager = CancelInTrickplay {
                cancel: Mutex::new(Some(cancel.clone())),
            };
            scanner = scanner.with_trickplay(Arc::new(manager), || TrickplayScanBehavior::Blocking);
        }
        CancelAt::Detached(manager) => {
            manager.db.set(db.clone()).expect("wired once");
            scanner = scanner
                .with_trickplay(Arc::clone(manager) as Arc<dyn TrickplayManager>, || {
                    TrickplayScanBehavior::NonBlocking
                });
        }
        CancelAt::Nowhere | CancelAt::Streams(_) => {}
    }
    (db, Arc::new(scanner))
}

/// Scans `target` with the defaults, cancellable through `cancel` and
/// reporting to `progress`.
async fn scan(
    scanner: &LibraryScanner,
    cancel: &ScanCancel,
    progress: Option<&ScanProgress>,
) -> ScanOutcome {
    let options = MetadataRefreshOptions::default();
    scanner
        .scan_target(
            &ScanTarget::All,
            match progress {
                Some(progress) => ScanRun::new(&options, &options, cancel).with_progress(progress),
                None => ScanRun::new(&options, &options, cancel),
            },
        )
        .await
        .expect("scan")
}

/// Adds a genre no item names, which the library-wide dead by-name sweep
/// deletes: the sign that the closing passes ran.
async fn seed_dead_genre(db: &Database) {
    sql::query(
        r#"INSERT INTO "BaseItems"
           ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
            "IsRepeat", "IsSeries", "IsVirtualItem", "Name", "CleanName")
           VALUES ('0D1C0D1C-0000-4000-8000-000000000001',
                   'MediaBrowser.Controller.Entities.Genre', 1, 0, 0, 0, 0, 0, 0,
                   'Orphan', 'orphan')"#,
    )
    .execute(db.writer())
    .await
    .expect("seed dead genre");
}

/// Whether the genre [`seed_dead_genre`] added is still there.
async fn dead_genre_left(db: &Database) -> bool {
    sql::query_scalar::<i64>(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Name" = 'Orphan'"#)
        .fetch_one(db.pool())
        .await
        .expect("dead genre")
        == 1
}

/// A probe that never returns (a hung ffprobe) cannot keep a cancelled
/// scan alive: the wait for it races the cancellation, the item it belongs
/// to is not written at all (nothing had been), its ffprobe is killed, and
/// no other item is started. The next scan writes every item whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_hung_probe_cannot_keep_a_cancelled_scan_alive() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    let (db, scanner) = movie_library(tmp.path(), &probe, Vec::new(), CancelAt::Nowhere).await;

    let cancel = ScanCancel::new();
    let running = tokio::spawn({
        let scanner = Arc::clone(&scanner);
        let cancel = cancel.clone();
        async move { scan(&scanner, &cancel, None).await }
    });
    let mut entered = probe.entered.subscribe();
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.wait_for(|e| *e))
        .await
        .expect("the first probe started")
        .expect("probe alive");
    // The probe never returns; only the cancellation ends the scan.
    cancel.cancel();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), running)
        .await
        .expect("the cancelled scan ended although its probe hangs")
        .expect("joined");
    assert!(outcome.stopped, "{outcome:?}");
    assert_eq!(outcome.created, 0, "{outcome:?}");
    assert!(movies(&db).await.is_empty(), "nothing half-written");
    // The scan aborts the probe's task (`JoinHandle::abort`) and returns
    // without waiting for it — deliberately, so a task stuck in blocking I/O
    // can never hold a cancelled scan. The runtime drops the aborted task's
    // future, and the ffprobe child with it, on a worker right after, which
    // need not be before the scan has returned: wait for it, bounded.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        probe.killed.subscribe().wait_for(|killed| *killed),
    )
    .await
    .expect("the hung probe was dropped (its ffprobe killed)")
    .expect("probe alive");

    // The next scan picks everything up; the probe answers from now on.
    scanner.scan_all().await.expect("rescan");
    assert_eq!(
        movies(&db).await,
        vec![
            ("Alien (1979)".to_owned(), true, 1),
            ("Blade Runner (1982)".to_owned(), true, 1),
            ("Heat (1995)".to_owned(), true, 1),
        ]
    );
}

/// A cancellation that lands after an item's row was saved (here: as its
/// streams are written, before its chapters) leaves the row unstamped. A
/// stamped row whose file did not change is never probed again, so the
/// chapters the cancel skipped would stay lost; the next scan writes them.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_after_the_row_is_saved_leaves_the_item_to_refresh() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let cancel = ScanCancel::new();
    let (db, scanner) =
        movie_library(tmp.path(), &probe, Vec::new(), CancelAt::Streams(&cancel)).await;

    let outcome = scan(&scanner, &cancel, None).await;

    assert!(outcome.stopped, "{outcome:?}");
    let saved = movies(&db).await;
    let [(name, false, 1)] = saved.as_slice() else {
        panic!("one movie saved as far as it got, without the stamp: {saved:?}");
    };
    assert_eq!(chapters(&db, name).await, 0);

    scanner.scan_all().await.expect("rescan");
    assert_eq!(
        movies(&db).await,
        vec![
            ("Alien (1979)".to_owned(), true, 1),
            ("Blade Runner (1982)".to_owned(), true, 1),
            ("Heat (1995)".to_owned(), true, 1),
        ]
    );
    assert_eq!(chapters(&db, name).await, 3, "what the cancel skipped");
}

/// A new video's trickplay refresh runs after its first save, which its rows
/// need. A cancel there leaves the saved row unstamped, and the item counts as
/// created (and is announced), since its row is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_in_a_new_videos_trickplay_counts_it_created_and_unstamped() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let cancel = ScanCancel::new();
    let (db, scanner) =
        movie_library(tmp.path(), &probe, Vec::new(), CancelAt::Trickplay(&cancel)).await;

    let outcome = scan(&scanner, &cancel, None).await;

    assert!(outcome.stopped, "{outcome:?}");
    assert_eq!(outcome.created, 1, "{outcome:?}");
    let saved = movies(&db).await;
    assert!(
        matches!(saved.as_slice(), [(_, false, 1)]),
        "saved, without the stamp: {saved:?}"
    );

    scanner.scan_all().await.expect("rescan");
    assert!(
        movies(&db).await.iter().all(|(_, stamped, _)| *stamped),
        "{:?}",
        movies(&db).await
    );
}

/// Waits, bounded, for `counter` to reach `n`.
async fn settle(counter: &tokio::sync::watch::Sender<usize>, n: usize) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        counter.subscribe().wait_for(|count| *count >= n),
    )
    .await
    .expect("in time")
    .expect("alive");
}

/// With NonBlocking timing, a video's trickplay refresh is detached once its
/// row and streams are saved, by id, so it reads both back rather than
/// carrying the scan's copies (gl-233): a new video's, and a stored one's
/// whose file changed, which Blocking runs before its save. The detached
/// refreshes follow the cancellation of the scan that started them, after it
/// has returned.
#[tokio::test(flavor = "multi_thread")]
async fn a_detached_trickplay_refresh_starts_by_id_after_the_save_and_follows_its_scans_cancel() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let trickplay = DetachedTrickplay::new();
    let (db, scanner) = movie_library(
        tmp.path(),
        &probe,
        Vec::new(),
        CancelAt::Detached(&trickplay),
    )
    .await;
    let items = FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()));
    // The paths of the refreshes from `from` on, each checked as it found
    // its item.
    let seen_as_saved = async |from: usize| {
        let seen = trickplay.seen.lock().expect("seen").clone();
        let mut paths = Vec::new();
        for (item, by_id, date_modified, streams) in &seen[from..] {
            let stored = items
                .retrieve_item(*item)
                .await
                .expect("read")
                .expect("row");
            assert!(*by_id, "a detached refresh comes by id: {seen:?}");
            assert_eq!(
                *date_modified, stored.date_modified,
                "it starts after the item's save: {seen:?}"
            );
            assert_eq!(*streams, 1, "and after its streams': {seen:?}");
            paths.push(stored.path.expect("path"));
        }
        paths
    };

    let first = ScanCancel::new();
    scan(&scanner, &first, None).await;
    settle(&trickplay.started, 3).await;
    assert_eq!(seen_as_saved(0).await.len(), 3);
    assert_eq!(*trickplay.dropped.borrow(), 0, "they outlive their scan");
    first.cancel();
    settle(&trickplay.dropped, 3).await;

    std::fs::File::options()
        .write(true)
        .open(tmp.path().join("movies/Heat (1995)/Heat (1995).mkv"))
        .expect("open")
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_hours(1))
        .expect("touch");
    let second = ScanCancel::new();
    scan(&scanner, &second, None).await;
    settle(&trickplay.started, 4).await;
    let again = seen_as_saved(3).await;
    assert!(
        matches!(again.as_slice(), [path] if path.ends_with("Heat (1995).mkv")),
        "only the changed video again: {again:?}"
    );
    second.cancel();
    settle(&trickplay.dropped, 4).await;
}

/// What a crash or a kill leaves while an item's streams are written: its row
/// must not carry the refresh stamp yet, or the next scan, seeing the file
/// unchanged, would never write them. A trigger records the row's stamp at
/// that moment, for new items and for a stored one whose file changed. The
/// stamp lands once the item is done; a validation-only pass, which earns
/// none, puts the stored one back.
#[rstest::rstest]
#[case::new_items(true, MetadataRefreshMode::Default)]
#[case::changed_file(false, MetadataRefreshMode::Default)]
#[case::validation_only(false, MetadataRefreshMode::ValidationOnly)]
#[tokio::test(flavor = "multi_thread")]
async fn no_row_is_stamped_while_its_streams_are_written(
    #[case] new: bool,
    #[case] mode: MetadataRefreshMode,
) {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let (db, scanner) = movie_library(tmp.path(), &probe, Vec::new(), CancelAt::Nowhere).await;
    if !new {
        scanner.scan_all().await.expect("first scan");
        std::fs::File::options()
            .write(true)
            .open(tmp.path().join("movies/Heat (1995)/Heat (1995).mkv"))
            .expect("open")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_hours(1))
            .expect("touch");
    }
    let before = stamp(&db, "Heat (1995)").await;
    record_writes(
        &db,
        r#"INSERT ON "MediaStreamInfos""#,
        r#"EXISTS (SELECT 1 FROM "BaseItems" WHERE "Id" = NEW."ItemId")"#,
        r#"SELECT "DateLastRefreshed" FROM "BaseItems" WHERE "Id" = NEW."ItemId""#,
    )
    .await;
    let options = MetadataRefreshOptions {
        metadata_refresh_mode: mode,
        image_refresh_mode: mode,
        ..MetadataRefreshOptions::default()
    };

    scanner
        .scan_target(
            &ScanTarget::All,
            ScanRun::new(&options, &options, &ScanCancel::new()),
        )
        .await
        .expect("scan");

    let seen: Vec<Option<String>> = take_writes(&db)
        .await
        .into_iter()
        .map(|(_, stamp)| stamp)
        .collect();
    assert_eq!(seen, vec![None; if new { 3 } else { 1 }]);
    let after = stamp(&db, "Heat (1995)").await;
    if mode == MetadataRefreshMode::ValidationOnly {
        assert!(before.is_some());
        assert_eq!(after, before, "the stored stamp is put back");
    } else {
        assert!(after.is_some() && after > before, "{before:?} -> {after:?}");
        assert!(
            movies(&db).await.iter().all(|(_, stamped, _)| *stamped),
            "{:?}",
            movies(&db).await
        );
    }
}

/// A cancellation that lands during the last item (here: when the item walk
/// reports its 96 %) skips the pruning and the closing passes: a vanished
/// movie's row stays until the next scan, which prunes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_after_the_last_item_skips_the_pruning() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let (db, scanner) = movie_library(tmp.path(), &probe, Vec::new(), CancelAt::Nowhere).await;
    scanner.scan_all().await.expect("first scan");
    std::fs::remove_dir_all(tmp.path().join("movies/Heat (1995)")).expect("remove");

    let cancel = ScanCancel::new();
    let at_96 = {
        let cancel = cancel.clone();
        move |percent: f64| {
            if percent >= 96.0 {
                cancel.cancel();
            }
        }
    };
    let outcome = scan(&scanner, &cancel, Some(&at_96)).await;
    assert!(outcome.stopped, "{outcome:?}");
    assert_eq!(outcome.removed, 0, "no pruning after the cancellation");
    assert_eq!(
        movies(&db).await.len(),
        3,
        "the vanished row is still there"
    );

    let outcome = scanner.scan_all().await.expect("rescan");
    assert_eq!(outcome.removed, 1, "{outcome:?}");
    assert_eq!(movies(&db).await.len(), 2);
}

/// `RunPostScanTasks` takes the scan's token: a cancellation between two
/// closing passes stops before the next one (here the dead by-name sweep
/// never runs), and the progress never reaches 100 %.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_between_closing_passes_skips_the_rest() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let (db, scanner) = movie_library(tmp.path(), &probe, Vec::new(), CancelAt::Nowhere).await;
    seed_dead_genre(&db).await;

    let cancel = ScanCancel::new();
    let reported = Arc::new(Mutex::new(Vec::new()));
    let after_first_pass = {
        let cancel = cancel.clone();
        let reported = Arc::clone(&reported);
        move |percent: f64| {
            reported.lock().expect("reported").push(percent);
            if percent > 96.0 {
                cancel.cancel();
            }
        }
    };
    let outcome = scan(&scanner, &cancel, Some(&after_first_pass)).await;
    assert!(outcome.stopped, "{outcome:?}");
    assert_eq!(outcome.created, 3, "every item was scanned");
    assert!(
        dead_genre_left(&db).await,
        "the dead by-name sweep never ran"
    );
    let reported = reported.lock().expect("reported").clone();
    assert!(reported.contains(&96.0), "{reported:?}");
    assert!(reported.iter().all(|p| *p < 100.0), "{reported:?}");
    assert!(
        reported.windows(2).all(|w| w[0] <= w[1]),
        "progress only moves forward: {reported:?}"
    );

    let outcome = scanner.scan_all().await.expect("rescan");
    assert!(!outcome.stopped);
    assert!(!dead_genre_left(&db).await, "the next scan runs the passes");
}

/// An item refresh's closing passes are the touched items' only: the
/// library-wide passes (here the dead by-name sweep) never run for it; the
/// next library scan runs them.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_refresh_runs_no_library_wide_closing_pass() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let (db, scanner) = movie_library(tmp.path(), &probe, Vec::new(), CancelAt::Nowhere).await;
    seed_dead_genre(&db).await;
    let heat = tmp.path().join("movies/Heat (1995)/Heat (1995).mkv");
    let options = MetadataRefreshOptions::default();
    let outcome = scanner
        .scan_target(
            &ScanTarget::Items(vec![heat.to_string_lossy().into_owned()]),
            ScanRun::new(&options, &options, &ScanCancel::new())
                .with_passes(ferrofin_core::ScanPasses::Touched),
        )
        .await
        .expect("item refresh");
    assert_eq!(outcome.created, 1, "{outcome:?}");
    assert!(dead_genre_left(&db).await, "no dead by-name sweep");

    scanner.scan_all().await.expect("scan");
    assert!(!dead_genre_left(&db).await);
}

/// A priority lane holding one item refresh, handed out once `ready`.
struct ReadyLane {
    ready: std::sync::atomic::AtomicBool,
    pending: Mutex<Option<ferrofin_core::LaneRefresh>>,
    served: Mutex<Vec<ScanOutcome>>,
}

impl ferrofin_core::PriorityLane for ReadyLane {
    fn next(&self) -> Option<ferrofin_core::LaneRefresh> {
        if self.ready.load(std::sync::atomic::Ordering::SeqCst) {
            self.pending.lock().expect("lock").take()
        } else {
            None
        }
    }
    fn done(
        &self,
        _refresh: ferrofin_core::LaneRefresh,
        outcome: &Result<ScanOutcome, ServiceError>,
    ) {
        let outcome = *outcome.as_ref().expect("served refresh");
        self.served.lock().expect("lock").push(outcome);
    }
}

/// A refresh that arrives while the scan runs its closing passes is served
/// between two of them — it does not wait for the rest — and the passes
/// then go on.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_refresh_is_served_between_closing_passes() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let (db, scanner) = movie_library(tmp.path(), &probe, Vec::new(), CancelAt::Nowhere).await;
    seed_dead_genre(&db).await;
    let heat = tmp.path().join("movies/Heat (1995)/Heat (1995).mkv");
    let options = MetadataRefreshOptions::default();
    let lane = Arc::new(ReadyLane {
        ready: std::sync::atomic::AtomicBool::new(false),
        pending: Mutex::new(Some(ferrofin_core::LaneRefresh {
            target: ScanTarget::Items(vec![heat.to_string_lossy().into_owned()]),
            options: options.clone(),
            ancestors: options.clone(),
            passes: ferrofin_core::ScanPasses::Touched,
            cancel: ScanCancel::new(),
            key: 1,
        })),
        served: Mutex::new(Vec::new()),
    });
    // Ready once the first closing pass is done (past 96 %).
    let after_first_pass = {
        let lane = Arc::clone(&lane);
        move |percent: f64| {
            if percent > 96.0 {
                lane.ready.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    };
    let cancel = ScanCancel::new();
    let outcome = scanner
        .scan_target(
            &ScanTarget::All,
            ScanRun::new(&options, &options, &cancel)
                .with_progress(&after_first_pass)
                .with_lane(lane.as_ref()),
        )
        .await
        .expect("scan");
    assert!(!outcome.stopped);
    let served = lane.served.lock().expect("lock").clone();
    assert_eq!(served.len(), 1, "served between two closing passes");
    assert_eq!(
        served[0].unchanged, 1,
        "Heat was already scanned: {served:?}"
    );
    assert!(!dead_genre_left(&db).await, "the passes went on");
}

/// PNG magic: the artwork pass stores only bytes it recognizes as an image.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nART";

/// A plugin artwork source. `hang` never answers its FIRST request (an image
/// host behind a rate limiter's retries), reporting when it started and
/// whether its wait was dropped; otherwise it answers a Primary at once.
struct PluginArt {
    name: &'static str,
    hang: Option<std::sync::atomic::AtomicBool>,
    entered: tokio::sync::watch::Sender<bool>,
    dropped: Arc<tokio::sync::watch::Sender<bool>>,
}

impl PluginArt {
    fn new(name: &'static str, hang: bool) -> Arc<Self> {
        Arc::new(Self {
            name,
            hang: hang.then(|| std::sync::atomic::AtomicBool::new(true)),
            entered: tokio::sync::watch::Sender::new(false),
            dropped: Arc::new(tokio::sync::watch::Sender::new(false)),
        })
    }
}

#[async_trait]
impl DynamicMetadataProvider for PluginArt {
    fn name(&self) -> &str {
        self.name
    }
    fn library_gated(&self) -> bool {
        true
    }
    async fn lookup(
        &self,
        _item: &DynamicMetadataLookup,
    ) -> Result<Option<DynamicMetadataResult>, ServiceError> {
        Ok(None)
    }
    fn image_types(&self, _: &str) -> &[ImageType] {
        &[ImageType::Primary, ImageType::Backdrop]
    }
    async fn images(
        &self,
        _item: &DynamicMetadataLookup,
    ) -> Result<Vec<RemoteImageInfo>, ServiceError> {
        let Some(first) = &self.hang else {
            return Ok(vec![RemoteImageInfo {
                type_: ImageType::Primary,
                url: Some("plugin:poster".to_owned()),
                ..RemoteImageInfo::default()
            }]);
        };
        if !first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        let _flag = KillFlag(Arc::clone(&self.dropped), false);
        self.entered.send_replace(true);
        std::future::pending().await
    }
    async fn download_image(&self, _: &str) -> Result<Option<Vec<u8>>, ServiceError> {
        Ok(Some(PNG.to_vec()))
    }
}

/// `(image type, path)` of every stored image row.
async fn image_rows(db: &Database) -> Vec<(i32, String)> {
    sql::query_as(r#"SELECT "ImageType", "Path" FROM "BaseItemImageInfos" ORDER BY "Path""#)
        .fetch_all(db.pool())
        .await
        .expect("images")
}

/// An image source that never answers cannot keep a cancelled scan alive
/// (nor a shutdown waiting on it): the artwork fetch races the
/// cancellation. The artwork already on disk by then (the other source's
/// Primary) is what the item is saved with — no row points at a missing
/// file, no downloaded file is left unrecorded — and the cut-short refresh
/// is not stamped, so the next scan repeats it. No other item is started.
#[tokio::test(flavor = "multi_thread")]
async fn a_hung_image_provider_cannot_keep_a_cancelled_scan_alive() {
    let tmp = tempfile::tempdir().expect("tmp");
    let probe = HeldProbe::new();
    probe.release.add_permits(1);
    let hung = PluginArt::new("slow-art", true);
    let art: Vec<Arc<dyn DynamicMetadataProvider>> = vec![
        PluginArt::new("quick-art", false),
        Arc::clone(&hung) as Arc<dyn DynamicMetadataProvider>,
    ];
    let (db, scanner) = movie_library(tmp.path(), &probe, art, CancelAt::Nowhere).await;

    let cancel = ScanCancel::new();
    let running = tokio::spawn({
        let scanner = Arc::clone(&scanner);
        let cancel = cancel.clone();
        async move { scan(&scanner, &cancel, None).await }
    });
    let mut entered = hung.entered.subscribe();
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.wait_for(|e| *e))
        .await
        .expect("the hung image request started")
        .expect("provider alive");
    cancel.cancel();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), running)
        .await
        .expect("the cancelled scan ended although its image request hangs")
        .expect("joined");
    assert!(outcome.stopped, "{outcome:?}");
    assert_eq!(outcome.created, 1, "{outcome:?}");
    assert!(*hung.dropped.borrow(), "the hung request was dropped");
    let saved = movies(&db).await;
    assert_eq!(saved.len(), 1, "no other item started: {saved:?}");
    assert!(
        !saved[0].1,
        "the cut-short refresh is not stamped: {saved:?}"
    );
    assert_eq!(saved[0].2, 1, "the item is whole: {saved:?}");
    let images = image_rows(&db).await;
    assert_eq!(images.len(), 1, "the quick Primary only: {images:?}");
    assert_eq!(images[0].0, ImageType::Primary.json_value(), "{images:?}");
    assert!(Path::new(&images[0].1).exists(), "{images:?}");

    // The next scan finishes it, and the rest; the source answers now.
    let outcome = scanner.scan_all().await.expect("rescan");
    assert!(!outcome.stopped, "{outcome:?}");
    let saved = movies(&db).await;
    assert_eq!(saved.len(), 3, "{saved:?}");
    assert!(
        saved
            .iter()
            .all(|(_, stamped, streams)| *stamped && *streams == 1),
        "{saved:?}"
    );
}
