//! The mark on a playlist or box set whose `playlist.xml` or
//! `collection.xml` is older than the database (gl-2318): who sets it, what
//! clears it, and when it counts. That a refresh and a scan write such a file
//! instead of reading it is in `container_refresh_tests` and
//! `container_scan_tests`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::library::SelfWriteGuard;
use ferrofin_traits::persistence::ItemPersistenceService as _;
use ferrofin_traits::providers::{ItemUpdateType, ProviderManager as _};
use rstest::rstest;
use uuid::Uuid;

use super::container_refresh_tests::{
    Change, FRIEND, GUEST, Lab, default_refresh, full_refresh, killed_before_the_file,
    media_library, replace_all,
};
use crate::test_support::{fetch_item, library_manager_over, seed_item};

impl Lab {
    async fn is_stale(&self, id: Uuid) -> bool {
        let change = self.persistence.stale_container_file(id).await;
        change.expect("read").is_some()
    }

    async fn library_saves(&self, saves: bool) {
        self.folders
            .update_library_options("Media", &media_library(self.root.path(), saves))
            .await
            .expect("options");
    }
}

/// Another user's share added to the file by hand.
fn shared_by_hand(xml: &str) -> String {
    let share = format!(
        "<Share><UserId>{}</UserId><CanEdit>false</CanEdit></Share></Shares>",
        GUEST.hyphenated()
    );
    xml.replace("</Shares>", &share)
}

/// A folder nothing can be written into, until it is dropped.
struct ReadOnly(PathBuf);

impl ReadOnly {
    /// `None` when this process ignores permission bits (root).
    fn new(folder: &Path) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return None;
        }
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        Some(Self(folder.to_owned()))
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// The ticket's sequence: a share is taken away while the file cannot be
/// written, and refreshes run before and after it can be again. Then a
/// user's own edit of the file is read, as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_that_failed_is_done_by_a_later_refresh() {
    let lab = Lab::new().await;
    let id = lab.playlist().await;
    let file = lab.file(id).await;
    let manager = lab.playlists(lab.providers.clone());
    let Some(read_only) = ReadOnly::new(file.parent().expect("folder")) else {
        return;
    };
    Change::Revoke.make(&manager, id).await.expect("change");
    for options in [default_refresh(), full_refresh(), replace_all()] {
        let refreshed = lab.providers.refresh_full_item(id, &options).await;
        refreshed.expect("a file that cannot be written fails no refresh");
        assert_eq!(lab.state(id).await, Change::Revoke.outcome());
        assert!(lab.is_stale(id).await);
    }
    assert_eq!(lab.read_file(id).await.shares.len(), 1, "never written");

    drop(read_only);
    let refreshed = lab.providers.refresh_full_item(id, &full_refresh()).await;
    refreshed.expect("refresh");
    assert_eq!(lab.state(id).await, Change::Revoke.outcome());
    assert_eq!(lab.file_state(id).await, Change::Revoke.outcome());
    assert!(!lab.is_stale(id).await);

    lab.file_is_newer(id, |xml| {
        xml.replace("<LocalTitle>Mix<", "<LocalTitle>By hand<")
    })
    .await;
    let refreshed = lab
        .providers
        .refresh_full_item(id, &default_refresh())
        .await;
    refreshed.expect("refresh");
    assert_eq!(lab.state(id).await.name, "By hand");
}

/// Runs `then` with the number of the write (from 0) as a file is about to be
/// written: its text is made by then.
struct WhileWriting<F> {
    then: F,
    writes: AtomicUsize,
}

impl<F: Fn(usize) + Send + Sync> SelfWriteGuard for WhileWriting<F> {
    fn begin(&self, _path: &str) {
        (self.then)(self.writes.fetch_add(1, Ordering::SeqCst));
    }
    fn complete(&self, _path: &str, _refresh_path: bool) {}
}

/// Takes [`FRIEND`]'s share away as the next file is written, by a server
/// that marks its changes or by the version before it, which does not.
/// `then` runs with the number of each write too.
fn revoke_while_writing(
    lab: &Arc<Lab>,
    id: Uuid,
    marks: bool,
    then: impl Fn(usize) + Send + Sync + 'static,
) {
    let revoking = Arc::downgrade(lab);
    let then = move |write| {
        then(write);
        if write > 0 {
            return;
        }
        let lab = revoking.upgrade().expect("lab");
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                killed_before_the_file(&lab, id, Change::Revoke).await;
                if !marks {
                    let change = lab.persistence.stale_container_file(id).await;
                    let change = change.expect("read").expect("a mark");
                    let cleared = lab.persistence.clear_stale_container_file(id, &change);
                    cleared.await.expect("clear");
                }
            });
        });
    };
    lab.writes.set(Arc::new(WhileWriting {
        then,
        writes: AtomicUsize::new(0),
    }));
}

/// The file written lacks the change made meanwhile, so that one's mark stays
/// when the older one's is cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_made_while_the_file_is_written_keeps_its_mark() {
    let lab = Arc::new(Lab::new().await);
    let id = lab.playlist().await;
    let marked = lab.persistence.mark_container_file_stale(id).await;
    marked.expect("mark");
    revoke_while_writing(&lab, id, true, |_| ());

    let written = lab.saver.save(id, ItemUpdateType::MetadataEdit).await;
    assert!(written.expect("write"));

    assert_eq!(lab.read_file(id).await.shares.len(), 1, "the older text");
    assert!(lab.is_stale(id).await);
    let refreshed = lab.providers.refresh_full_item(id, &full_refresh()).await;
    refreshed.expect("refresh");
    assert_eq!(lab.file_state(id).await, Change::Revoke.outcome());
}

/// In a rolling update the previous version takes the share away while the
/// new one's start writes the file: its change ends up in the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_written_at_the_start_holds_what_the_previous_version_changed_meanwhile() {
    let lab = Arc::new(Lab::new().await);
    let id = lab.playlist().await;
    let marked = lab.persistence.mark_container_file_stale(id).await;
    marked.expect("mark");
    revoke_while_writing(&lab, id, false, |_| ());

    let did = lab.saver.write_stale_files().await.expect("written");

    assert_eq!((did.written, did.pending), (1, 0));
    assert_eq!(lab.file_state(id).await, Change::Revoke.outcome());
    assert!(!lab.is_stale(id).await);
}

/// The same when that second write fails: the file is out of date again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_the_start_cannot_write_a_second_time_stays_marked() {
    let lab = Arc::new(Lab::new().await);
    let id = lab.playlist().await;
    let folder = lab.file(id).await.parent().expect("folder").to_owned();
    let Some(probe) = ReadOnly::new(&folder) else {
        return;
    };
    drop(probe);
    let marked = lab.persistence.mark_container_file_stale(id).await;
    marked.expect("mark");
    let read_only = Arc::new(Mutex::new(None));
    revoke_while_writing(&lab, id, false, {
        let read_only = Arc::clone(&read_only);
        move |write| {
            if write == 1 {
                *read_only.lock().expect("lock") = ReadOnly::new(&folder);
            }
        }
    });

    let did = lab.saver.write_stale_files().await.expect("written");

    assert_eq!((did.written, did.pending), (0, 1));
    assert!(lab.is_stale(id).await);
    read_only.lock().expect("lock").take();
}

/// The start writes what it can: one folder that refuses the write stops no
/// other file and is one line for the log, and the next start tries again. A
/// file without a mark is a user's to edit, and the start leaves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_start_writes_every_file_left_out_of_date() {
    let lab = Lab::new().await;
    let (closed, open, own) = (
        lab.playlist().await,
        lab.playlist().await,
        lab.playlist().await,
    );
    for id in [closed, open] {
        killed_before_the_file(&lab, id, Change::Revoke).await;
    }
    lab.file_is_newer(own, |xml| shared_by_hand(&xml)).await;
    let folder = lab.file(closed).await;
    let Some(read_only) = ReadOnly::new(folder.parent().expect("folder")) else {
        return;
    };

    let did = lab.saver.write_stale_files().await.expect("written");
    assert_eq!((did.written, did.pending), (1, 1));
    let first = did.first_error.expect("the failure");
    assert!(first.starts_with(&closed.to_string()), "{first}");
    assert_eq!(lab.read_file(open).await.shares.len(), 0);
    assert_eq!(lab.read_file(closed).await.shares.len(), 1);
    assert_eq!(lab.read_file(own).await.shares.len(), 2);
    // Its own write is no change for the next scan to read.
    let saved = lab.row(open).await.date_last_saved.expect("a save");
    let written = std::fs::metadata(lab.file(open).await).expect("file");
    let written = DateTime::<Utc>::from(written.modified().expect("date"));
    assert!(saved >= written, "{saved} < {written}");

    drop(read_only);
    let did = lab.saver.write_stale_files().await.expect("written");
    assert_eq!((did.written, did.pending), (1, 0));
    assert_eq!(lab.read_file(closed).await.shares.len(), 0);
    let did = lab.saver.write_stale_files().await.expect("written");
    assert_eq!((did.written, did.pending), (0, 0));
}

/// A library that does not save into its folders: its files are never
/// written, so a change leaves no mark, and the file is read as before
/// (CLAUDE.md, "without the library's opt-in"), also what it still says of a
/// share taken away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_the_server_may_not_write_has_no_mark() {
    let lab = Lab::new().await;
    let id = lab.container_in_the_library(BaseItemKind::Playlist).await;
    lab.library_saves(false).await;
    let before = std::fs::read(lab.file(id).await).expect("read");

    let manager = lab.playlists(lab.providers.clone());
    Change::Revoke.make(&manager, id).await.expect("change");
    assert!(!lab.is_stale(id).await);
    let refreshed = lab.providers.refresh_full_item(id, &full_refresh()).await;
    refreshed.expect("refresh");

    assert_eq!(lab.state(id).await.shares, [(FRIEND, true)]);
    assert_eq!(std::fs::read(lab.file(id).await).expect("read"), before);
}

/// The library's opt-in switched while a file is out of date. A mark counts
/// only while the file may be written: it goes when it is met in a library
/// that was closed since, so a user's edit there is read again, and it holds
/// in one that was opened.
#[rstest]
#[case::closed(true, false)]
#[case::opened(false, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mark_counts_while_the_library_lets_the_file_be_written(
    #[case] then: bool,
    #[case] now: bool,
    #[values(false, true)] at_the_start: bool,
) {
    let lab = Lab::new().await;
    let id = lab.container_in_the_library(BaseItemKind::Playlist).await;
    lab.library_saves(then).await;
    killed_before_the_file(&lab, id, Change::Rename).await;
    assert!(lab.is_stale(id).await);
    lab.library_saves(now).await;

    if at_the_start {
        let did = lab.saver.write_stale_files().await.expect("written");
        assert_eq!((did.written, did.pending), (usize::from(now), 0));
        assert!(!lab.is_stale(id).await);
    }
    lab.file_is_newer(id, |xml| shared_by_hand(&xml)).await;
    let refreshed = lab
        .providers
        .refresh_full_item(id, &default_refresh())
        .await;
    refreshed.expect("refresh");

    assert!(!lab.is_stale(id).await);
    let (name, shares) = match (now, at_the_start) {
        // The edit of a file that is out of date is written over.
        (true, false) => ("Renamed", vec![(FRIEND, true)]),
        (true, true) => ("Renamed", vec![(FRIEND, true), (GUEST, false)]),
        (false, _) => ("Mix", vec![(FRIEND, true), (GUEST, false)]),
    };
    let state = lab.state(id).await;
    assert_eq!((&*state.name, state.shares), (name, shares));
    assert_eq!(
        lab.read_file(id).await.item.item.name.as_deref(),
        Some(name)
    );
}

/// The metadata editor stores its edit in several steps and writes the file
/// after the last: from the first on, the file is out of date. A playlist
/// credits nobody, so its people are no step.
#[rstest]
#[case::playlist(BaseItemKind::Playlist, false, true)]
#[case::box_set_people(BaseItemKind::BoxSet, true, true)]
#[case::box_set(BaseItemKind::BoxSet, false, true)]
#[case::movie_people(BaseItemKind::Movie, true, false)]
#[case::movie(BaseItemKind::Movie, false, false)]
#[tokio::test]
async fn an_edit_marks_the_file_from_its_first_step(
    #[case] kind: BaseItemKind,
    #[case] people: bool,
    #[case] marked: bool,
) {
    let lab = Lab::new().await;
    let id = Uuid::from_u128(0xE1);
    seed_item(&lab.db, id, kind).await;
    let row = fetch_item(&lab.db, id).await;
    let library = library_manager_over(lab.db.clone());

    if people {
        library.update_people(&row, &[]).await.expect("people");
    } else {
        library.update_items(&[row], None).await.expect("row");
    }

    assert_eq!(lab.is_stale(id).await, marked);
}

/// The mark goes with its container, and an item without a row gets none.
#[tokio::test]
async fn a_deleted_container_leaves_no_mark() {
    let lab = Lab::new().await;
    let id = lab.playlist().await;
    for item in [id, Uuid::from_u128(0xDEAD)] {
        let marked = lab.persistence.mark_container_file_stale(item).await;
        marked.expect("mark");
    }
    let marks = lab.persistence.stale_container_files().await;
    assert_eq!(marks.expect("read"), [id]);

    let deleted = lab.persistence.delete_items(&[id]).await;
    deleted.expect("delete");
    let marks = lab.persistence.stale_container_files().await;
    assert_eq!(marks.expect("read").len(), 0);
}

/// A library whose share is not mounted, when the server starts or a user
/// refreshes the playlist: no folder is made under its mount point, and the
/// file is written once it is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_folder_is_made_that_is_not_there() {
    let lab = Lab::new().await;
    let id = lab.container_in_the_library(BaseItemKind::Playlist).await;
    killed_before_the_file(&lab, id, Change::Revoke).await;
    let (media, away) = (lab.root.path().join("media"), lab.root.path().join("away"));
    std::fs::rename(&media, &away).expect("unmount");
    std::fs::create_dir(&media).expect("mount point");

    let did = lab.saver.write_stale_files().await.expect("written");
    assert_eq!((did.written, did.pending), (0, 1));
    let refreshed = lab.providers.refresh_full_item(id, &full_refresh()).await;
    refreshed.expect("refresh");
    assert_eq!(std::fs::read_dir(&media).expect("read").count(), 0);

    std::fs::remove_dir(&media).expect("mount point");
    std::fs::rename(&away, &media).expect("mount");
    let did = lab.saver.write_stale_files().await.expect("written");
    assert_eq!((did.written, did.pending), (1, 0));
    assert_eq!(lab.read_file(id).await.shares.len(), 0);
}
