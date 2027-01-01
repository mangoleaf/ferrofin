//! A playlist changed while a library scan reads it (gl-2287): the scan reads
//! its row and `playlist.xml` first and writes both later, and must not undo a
//! change made in between ([`super::container_refresh_tests`] for a refresh).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::library::{LibraryManager as _, ScanTrigger};
use ferrofin_traits::providers::{MetadataRefreshOptions, ProviderManager};
use futures_util::FutureExt as _;
use rstest::rstest;
use tokio::sync::Notify;
use uuid::Uuid;

use super::container_refresh_tests::{
    Change, FRIEND, Lab, RefreshBeforeSave, UNHINDERED, bounded, default_refresh, full_refresh,
    killed_before_the_file, media_library, replace_all,
};
use super::item_data;
use crate::file_system::FerrofinFileSystem;
use crate::library_manager::FerrofinLibraryManager;
use crate::library_scan::LibraryScanner;
use crate::test_support::{concrete_library_manager_over, item_repository_over};

/// Holds a library scan back just before it asks for `item`'s metadata lock
/// the `at`th time: the first is before it saves the item, the second before
/// it merges the shares and entries of its `playlist.xml`. A change of the
/// playlist asks once, so its second is before it writes the file.
pub(super) struct Stop {
    item: Uuid,
    at: usize,
    asked: AtomicUsize,
    here: Notify,
    go: Notify,
}

impl Stop {
    pub(super) async fn reached(&self, item: Uuid) {
        if item == self.item && self.asked.fetch_add(1, Ordering::SeqCst) + 1 == self.at {
            self.here.notify_one();
            self.go.notified().await;
        }
    }
}

impl RefreshBeforeSave {
    /// The real provider manager, stopping at `at` ([`Stop`]).
    pub(super) fn stopping(lab: &Lab, item: Uuid, at: usize) -> Arc<Self> {
        let stop = Stop {
            item,
            at,
            asked: AtomicUsize::new(0),
            here: Notify::new(),
            go: Notify::new(),
        };
        Self::with_stop(lab, default_refresh(), Some(stop))
    }

    pub(super) async fn stopped(&self) {
        bounded(self.stop.as_ref().expect("stop").here.notified()).await;
    }

    fn go_on(&self) {
        self.stop.as_ref().expect("stop").go.notify_one();
    }
}

/// `Mix [playlist]` in the media library, scanned once and shared with
/// [`FRIEND`] by a `playlist.xml` that changed since.
struct ScannedMix {
    lab: Lab,
    id: Uuid,
}

impl ScannedMix {
    /// In a library that writes the file (`saves`), or that leaves it as the
    /// user wrote it.
    async fn new(saves: bool) -> Self {
        let lab = Lab::new().await;
        lab.folders
            .update_library_options("Media", &media_library(lab.root.path(), saves))
            .await
            .expect("options");
        let folder = lab.root.path().join("media").join("Mix [playlist]");
        std::fs::create_dir_all(&folder).expect("folder");
        let write = |overview: &str| {
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Item><LocalTitle>Mix</LocalTitle>\
                 <Overview>{overview}</Overview><Shares><Share><UserId>{}</UserId>\
                 <CanEdit>true</CanEdit></Share></Shares></Item>",
                FRIEND.simple()
            );
            std::fs::write(folder.join("playlist.xml"), xml).expect("playlist.xml");
        };
        write("first");
        let manager = lab.scanning(lab.providers.clone());
        scan(&manager).await;
        let id = crate::item_type_lookup::derive_item_id(
            BaseItemKind::Playlist,
            &folder.to_string_lossy(),
        )
        .expect("id");
        let mix = Self { lab, id };
        assert_eq!(mix.shares().await, [(FRIEND, true)]);
        // Dated after the save the scan stamped, as a user's edit is.
        tokio::time::sleep(Duration::from_millis(20)).await;
        write("read");
        mix
    }

    /// The playlist has the name and the shares `change` leaves it with.
    async fn is(&self, change: Change) {
        let expected = change.outcome();
        let row = self.lab.row(self.id).await;
        assert_eq!(row.name.as_deref(), Some(&*expected.name));
        assert_eq!(self.shares().await, expected.shares);
    }

    async fn shares(&self) -> Vec<(Uuid, bool)> {
        let mut conn = self.lab.db.pool().acquire().await.expect("connection");
        item_data::playlist_permissions_in(&mut conn, self.id)
            .await
            .expect("read")
            .expect("permissions")
            .shares
            .iter()
            .map(|share| (share.user_id, share.can_edit))
            .collect()
    }
}

impl Lab {
    /// The library manager over a real scanner of the media library, which
    /// locks and saves through `providers`.
    fn scanning(&self, providers: Arc<dyn ProviderManager>) -> Arc<FerrofinLibraryManager> {
        let scanner = Arc::new(self.scanner(providers));
        Arc::new(concrete_library_manager_over(self.db.clone()).with_scanner(scanner))
    }

    /// The scanner of [`scanning`](Self::scanning).
    pub(super) fn scanner(&self, providers: Arc<dyn ProviderManager>) -> LibraryScanner {
        LibraryScanner::new(
            Arc::clone(&self.folders),
            Arc::new(FerrofinFileSystem::new()),
            self.persistence.clone(),
        )
        .with_items(item_repository_over(self.db.clone()))
        .with_metadata_savers(providers)
    }
}

async fn scan(manager: &FerrofinLibraryManager) {
    let scanned = manager.run_library_scan(ScanTrigger::Api, None);
    assert!(bounded(scanned).await.expect("scan"), "scanned to its end");
}

fn scan_beside(library: &Arc<FerrofinLibraryManager>) -> tokio::task::JoinHandle<()> {
    let library = Arc::clone(library);
    tokio::spawn(async move { scan(&library).await })
}

/// A playlist renamed, or a share taken away, while a library scan reads the
/// playlist: before the scan saves the row it read, or after that and before
/// it merges what `playlist.xml` says.
#[rstest]
#[case::renamed_before_the_save(Change::Rename, 1, true)]
#[case::revoked_before_the_save(Change::Revoke, 1, true)]
#[case::revoked_before_the_merge(Change::Revoke, 2, true)]
#[case::revoked_before_the_save_file_kept(Change::Revoke, 1, false)]
#[case::revoked_before_the_merge_file_kept(Change::Revoke, 2, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_while_a_scan_reads_the_playlist_stays(
    #[case] change: Change,
    #[case] at: usize,
    #[case] saves: bool,
) {
    let mix = ScannedMix::new(saves).await;
    let (lab, id) = (&mix.lab, mix.id);
    let providers = RefreshBeforeSave::stopping(lab, id, at);
    let library = lab.scanning(providers.clone());
    let scanning = scan_beside(&library);
    providers.stopped().await;

    let manager = lab.playlists_over(library.clone(), lab.providers.clone());
    bounded(change.make(&manager, id)).await.expect("change");
    providers.go_on();
    bounded(scanning).await.expect("scan");
    mix.is(change).await;

    // The next scan does not read the file either: the change came after it.
    scan(&library).await;
    mix.is(change).await;
}

/// The scan begins after the change is stored and before its file is written,
/// so it reads the old file though it knows of the change.
#[rstest]
#[case::renamed(Change::Rename, true)]
#[case::revoked(Change::Revoke, true)]
#[case::revoked_file_kept(Change::Revoke, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_stays_when_a_scan_reads_the_file_before_it_is_written(
    #[case] change: Change,
    #[case] saves: bool,
) {
    let mix = ScannedMix::new(saves).await;
    let (lab, id) = (&mix.lab, mix.id);
    let scanned = RefreshBeforeSave::stopping(lab, id, 1);
    let library = lab.scanning(scanned.clone());
    let saved = RefreshBeforeSave::stopping(lab, id, 2);
    let changing = tokio::spawn({
        let manager = lab.playlists_over(library.clone(), saved.clone());
        async move { change.make(&manager, id).await }
    });
    saved.stopped().await;
    let scanning = scan_beside(&library);
    scanned.stopped().await;

    saved.go_on();
    bounded(changing).await.expect("join").expect("change");
    scanned.go_on();
    bounded(scanning).await.expect("scan");
    mix.is(change).await;

    scan(&library).await;
    mix.is(change).await;
}

/// The scan is in the middle of merging the file's shares: the entry lock,
/// which it takes for that, holds it there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_share_taken_away_while_a_scan_merges_the_file_stays_away() {
    let mix = ScannedMix::new(true).await;
    let (lab, id) = (&mix.lab, mix.id);
    let providers = RefreshBeforeSave::stopping(lab, id, 2);
    let library = lab.scanning(providers.clone());
    let edits = lab.persistence.playlist_entry_edits();
    let held = edits.lock().await;
    let scanning = scan_beside(&library);
    providers.stopped().await;
    providers.go_on();
    bounded(async {
        let free = || lab.providers.lock_item_metadata(id).now_or_never();
        while free().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    let manager = lab.playlists_over(library.clone(), lab.providers.clone());
    let changed = Change::Revoke.make(&manager, id);
    tokio::pin!(changed);
    let early = tokio::time::timeout(UNHINDERED, &mut changed).await;
    drop(held);
    match early {
        Ok(changed) => changed,
        Err(_) => bounded(changed).await,
    }
    .expect("change");
    bounded(scanning).await.expect("scan");

    mix.is(Change::Revoke).await;
}

/// The server was killed before it wrote the file of a change (gl-2318): a
/// scan writes the file and does not read it, whatever it is asked for.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_writes_a_file_that_was_never_written(
    #[values(Change::Grant, Change::Revoke, Change::Rename)] change: Change,
    #[values(default_refresh(), full_refresh(), replace_all())] options: MetadataRefreshOptions,
) {
    let mix = ScannedMix::new(true).await;
    let (lab, id) = (&mix.lab, mix.id);
    killed_before_the_file(lab, id, change).await;

    let row = lab.row(id).await;
    let scan = lab.scanning(lab.providers.clone());
    let scanned = scan.refresh_item_metadata(&row, &options);
    assert!(bounded(scanned).await.expect("scan"), "scanned to its end");

    mix.is(change).await;
    let file = lab.read_file(id).await;
    let shares: Vec<(Uuid, bool)> = file
        .shares
        .iter()
        .map(|share| (share.user_id, share.can_edit))
        .collect();
    let expected = change.outcome();
    assert_eq!(file.item.item.name, Some(expected.name));
    assert_eq!(shares, expected.shares);
}

/// The same when the change is stored after the scan has looked for one and
/// read the file: the merge of its members and shares looks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_share_whose_removal_was_never_written_stays_away_from_a_running_scan() {
    let mix = ScannedMix::new(true).await;
    let (lab, id) = (&mix.lab, mix.id);
    let providers = RefreshBeforeSave::stopping(lab, id, 2);
    let library = lab.scanning(providers.clone());
    let scanning = scan_beside(&library);
    providers.stopped().await;

    killed_before_the_file(lab, id, Change::Revoke).await;
    providers.go_on();
    bounded(scanning).await.expect("scan");

    mix.is(Change::Revoke).await;
}
