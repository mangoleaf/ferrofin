//! A playlist whose file names tracks no scan has stored yet (gl-2290): the
//! scan that stores them adds them, at the place the file gives them, and
//! `playlist.xml` never loses them meanwhile.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::writes::{record_table_writes, take_writes};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_model::playlists::PlaylistUpdateRequest;
use ferrofin_traits::collections::PlaylistManager as _;
use ferrofin_traits::events::EventManager;
use ferrofin_traits::persistence::ItemPersistenceService as _;
use ferrofin_traits::providers::{
    MetadataRefreshMode, MetadataRefreshOptions, ProviderManager as _,
};
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

use super::container_refresh_tests::{
    Change, Lab, OWNER, bounded, full_refresh, killed_before_the_file, replace_all,
};
use super::playlist_announcements_tests::Bus;
use super::{FerrofinPlaylistManager, read_entries};
use crate::item_data::parse_data;
use crate::item_type_lookup::derive_item_id;
use crate::library_changed_notifier::LibraryChangedNotifier;
use crate::library_scan::LibraryScanner;
use crate::test_support::{CapturedLogs, fetch_item};

const M3U: &str = "Lists/Mix.m3u";
const FOLDER: &str = "Mix [playlist]";

/// A `Music` library, scanned once, whose two playlists both name [`ENTRIES`].
struct Mixes {
    lab: Lab,
    scanner: LibraryScanner,
    music: PathBuf,
    later: PathBuf,
}

/// The tracks `Three` and `Four` are in the folder `later`, no library's at
/// first, and `Gone` is nowhere.
const ENTRIES: [&str; 5] = ["Three", "One", "Gone", "Four", "Two"];

impl Mixes {
    async fn new() -> Self {
        let lab = Lab::new().await;
        let (music, later) = (lab.root.path().join("music"), lab.root.path().join("later"));
        for (folder, tracks) in [(&music, ["One", "Two"]), (&later, ["Three", "Four"])] {
            std::fs::create_dir_all(folder.join("Album")).expect("album");
            for track in tracks {
                std::fs::write(folder.join(format!("Album/{track}.mp3")), b"").expect("track");
            }
        }
        std::fs::create_dir_all(music.join("Lists")).expect("lists");
        std::fs::create_dir_all(music.join(FOLDER)).expect("folder");
        let mixes = Self {
            scanner: lab.scanner(lab.providers.clone()),
            lab,
            music,
            later,
        };
        mixes.write(&ENTRIES);
        let kind = CollectionTypeOptions::music;
        mixes.add_library("Music", kind, &mixes.music).await;
        mixes.scan().await;
        mixes
    }

    fn path(&self, track: &str) -> String {
        let folder = match track {
            "One" | "Two" => &self.music,
            _ => &self.later,
        };
        let path = folder.join(format!("Album/{track}.mp3"));
        path.to_string_lossy().into_owned()
    }

    fn files(&self) -> [PathBuf; 2] {
        [
            self.music.join(M3U),
            self.music.join(FOLDER).join("playlist.xml"),
        ]
    }

    /// Both playlists' files, naming `entries`.
    fn write(&self, entries: &[&str]) {
        let paths = || entries.iter().map(|track| self.path(track));
        let m3u: String = paths().map(|path| path + "\n").collect();
        let [m3u_file, xml_file] = self.files();
        std::fs::write(m3u_file, m3u).expect("m3u");
        let items: String = paths()
            .map(|path| "<PlaylistItem><Path>".to_owned() + &path + "</Path></PlaylistItem>")
            .collect();
        let xml = format!("<Item><PlaylistItems>{items}</PlaylistItems></Item>");
        std::fs::write(xml_file, xml).expect("playlist.xml");
    }

    async fn add_library(&self, name: &str, kind: CollectionTypeOptions, path: &Path) {
        let options = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: path.to_string_lossy().into_owned(),
            }],
            save_local_metadata: true,
            ..LibraryOptions::default()
        };
        self.lab
            .folders
            .add_virtual_folder(name, Some(kind), &options)
            .await
            .expect("library");
    }

    async fn scan(&self) {
        let scan = bounded(self.scanner.scan_all());
        Box::pin(scan).await.expect("scan");
    }

    /// Makes `later` a library and scans everything.
    async fn later_arrives(&self) {
        let kind = CollectionTypeOptions::music;
        self.add_library("Later", kind, &self.later).await;
        self.scan().await;
    }

    /// Makes `later` a library and scans it alone, which stores its tracks and
    /// does not come to the playlists.
    async fn later_is_scanned_alone(&self) {
        let kind = CollectionTypeOptions::music;
        self.add_library("Later", kind, &self.later).await;
        let folders = self.lab.folders.get_virtual_folders().await.expect("all");
        let later = folders
            .iter()
            .find(|folder| folder.name.as_deref() == Some("Later"))
            .and_then(|folder| folder.item_id.as_deref())
            .and_then(|id| Uuid::parse_str(id).ok());
        assert!(later.is_some());
        let scan = bounded(self.scanner.scan(later));
        Box::pin(scan).await.expect("scan");
    }

    async fn remove(&self, playlist: &str, track: &str) {
        let playlist = self.playlist(playlist).simple().to_string();
        let entries = [self.track(track).simple().to_string()];
        let manager = self.manager();
        bounded(manager.remove_item_from_playlist(&playlist, &entries))
            .await
            .expect("remove");
    }

    /// Puts `tracks` in the place of the folder playlist's list.
    async fn replace(&self, tracks: &[&str]) {
        let update = PlaylistUpdateRequest {
            id: self.playlist(FOLDER),
            user_id: OWNER,
            ids: Some(tracks.iter().map(|track| self.track(track)).collect()),
            ..PlaylistUpdateRequest::default()
        };
        let manager = self.manager();
        bounded(manager.update_playlist(&update))
            .await
            .expect("update");
    }

    fn playlist(&self, playlist: &str) -> Uuid {
        id(BaseItemKind::Playlist, &self.music.join(playlist))
    }

    fn track(&self, track: &str) -> Uuid {
        id(BaseItemKind::Audio, Path::new(&self.path(track)))
    }

    fn manager(&self) -> FerrofinPlaylistManager {
        self.lab.playlists(self.lab.providers.clone())
    }

    async fn members(&self, playlist: &str) -> Vec<String> {
        let id = guid_to_db(self.playlist(playlist));
        let entries = read_entries(self.lab.db.pool(), &id).await.expect("read");
        let mut names = Vec::new();
        for (child, _) in entries {
            let row = fetch_item(&self.lab.db, Uuid::parse_str(&child).expect("uuid")).await;
            names.push(stem(&row.path.expect("path")));
        }
        names
    }

    /// The places of the entries `playlist` still waits for.
    async fn missing(&self, playlist: &str) -> Vec<usize> {
        let id = self.playlist(playlist);
        let missing = self.lab.persistence.missing_playlist_entries(id).await;
        missing.expect("read").into_iter().map(|m| m.0).collect()
    }

    /// The tracks `playlist.xml` lists.
    async fn listed(&self) -> Vec<String> {
        let file = self.lab.read_file(self.playlist(FOLDER)).await;
        let paths = file.children.into_iter().map(|child| child.path);
        paths.map(|path| stem(&path.expect("path"))).collect()
    }
}

fn id(kind: BaseItemKind, path: &Path) -> Uuid {
    derive_item_id(kind, &path.to_string_lossy()).expect("id")
}

fn stem(path: &str) -> String {
    let stem = Path::new(path).file_stem().expect("a file");
    stem.to_string_lossy().into_owned()
}

#[rstest]
#[tokio::test]
async fn entries_a_later_scan_stores_join_the_playlist(#[values(M3U, FOLDER)] playlist: &str) {
    let mixes = Mixes::new().await;
    assert_eq!(mixes.members(playlist).await, ["One", "Two"]);

    mixes.later_arrives().await;
    assert_eq!(
        mixes.members(playlist).await,
        ["Three", "One", "Four", "Two"]
    );
}

/// The playlists' own rows are not saved by that scan, yet clients hear that
/// they changed; the next scan has nothing to tell.
#[tokio::test]
async fn a_playlist_that_gets_its_entries_is_announced() {
    let mut mixes = Mixes::new().await;
    let bus = Arc::new(Bus::default());
    let events = Arc::clone(&bus) as Arc<dyn EventManager>;
    // Never fires on its own: the test flushes.
    let notifier = Arc::new(LibraryChangedNotifier::new(
        events,
        Duration::from_secs(3600),
    ));
    mixes.scanner = mixes.scanner.with_change_notifier(Arc::clone(&notifier));
    let updated = async || {
        notifier.flush().await;
        let pushes = std::mem::take(&mut *bus.0.lock().expect("lock"));
        let ids = pushes.into_iter().flat_map(|push| push.items_updated);
        ids.collect::<Vec<String>>()
    };
    mixes.later_arrives().await;
    let told = updated().await;
    for playlist in [M3U, FOLDER] {
        let id = mixes.playlist(playlist).simple().to_string();
        assert!(told.contains(&id), "{playlist}: {told:?}");
    }
    mixes.scan().await;
    assert_eq!(updated().await, [""; 0]);
}

/// A playlist file's entry counts only in a library with a collection type
/// (`PlaylistItemsProvider`); a `playlist.xml`'s wherever its item is stored.
#[tokio::test]
async fn a_playlist_files_entry_in_an_untyped_library_stays_out() {
    let mixes = Mixes::new().await;
    let untyped = CollectionTypeOptions::mixed;
    mixes.add_library("Later", untyped, &mixes.later).await;
    mixes.scan().await;
    assert_eq!(mixes.members(M3U).await, ["One", "Two"]);
    let joined = ["Three", "One", "Four", "Two"];
    assert_eq!(mixes.members(FOLDER).await, joined);
}

/// An entry that names its item by `<ItemId>` alone.
#[tokio::test]
async fn an_entry_by_id_is_kept_and_joins_too() {
    let mixes = Mixes::new().await;
    let id = mixes.playlist(FOLDER);
    let by_id = format!("<ItemId>{}</ItemId>", mixes.track("Three").simple());
    let by_path = format!("<Path>{}</Path>", mixes.path("Three"));
    mixes
        .lab
        .file_is_newer(id, |xml| xml.replace(&by_path, &by_id))
        .await;
    mixes.scan().await;
    let file = std::fs::read_to_string(mixes.lab.file(id).await).expect("read");
    assert!(file.contains(&by_id) && !file.contains(&by_path), "{file}");

    mixes.later_arrives().await;
    let joined = ["Three", "One", "Four", "Two"];
    assert_eq!(mixes.members(FOLDER).await, joined);
}

/// `playlist.xml` is written after a scan reads it and after a change made here;
/// `One` is taken out by hand, and only `One` goes.
#[tokio::test]
async fn playlist_xml_keeps_the_entries_that_name_nothing_stored() {
    let mixes = Mixes::new().await;
    assert_eq!(mixes.listed().await, ENTRIES);

    mixes.remove(FOLDER, "One").await;
    assert_eq!(mixes.listed().await, ["Three", "Gone", "Four", "Two"]);

    mixes.later_arrives().await;
    mixes.remove(FOLDER, "Two").await;
    assert_eq!(mixes.listed().await, ["Three", "Gone", "Four"]);
    assert_eq!(mixes.members(FOLDER).await, ["Three", "Four"]);
}

/// What the user did to the list stays: `One`, removed, does not come back,
/// nor does `Three`, removed after it joined, and `Two` stays where it was
/// put. An entry follows the one before it in the file that is still there.
#[rstest]
#[tokio::test]
async fn changes_made_by_hand_stay(#[values(M3U, FOLDER)] playlist: &str) {
    let mixes = Mixes::new().await;
    let id = mixes.playlist(playlist).simple().to_string();
    let two = mixes.track("Two").simple().to_string();
    let manager = mixes.manager();
    bounded(manager.move_item(&id, &two, 0, OWNER))
        .await
        .expect("move");
    assert_eq!(mixes.members(playlist).await, ["Two", "One"]);

    mixes.later_arrives().await;
    let joined = mixes.members(playlist).await;
    assert_eq!(joined, ["Three", "Two", "One", "Four"]);

    mixes.remove(playlist, "One").await;
    mixes.remove(playlist, "Three").await;
    mixes.scan().await;
    assert_eq!(mixes.members(playlist).await, ["Two", "Four"]);
}

/// A track added by hand before a scan would add it is there once, where the
/// user put it, and does not come back once the user takes it out.
#[rstest]
#[tokio::test]
async fn a_track_added_by_hand_is_the_users(#[values(M3U, FOLDER)] playlist: &str) {
    let mixes = Mixes::new().await;
    mixes.later_is_scanned_alone().await;
    assert_eq!(mixes.members(playlist).await, ["One", "Two"]);

    let (id, tracks) = (mixes.playlist(playlist), ["Three", "Four"]);
    let tracks = tracks.map(|track| mixes.track(track));
    let manager = mixes.manager();
    bounded(manager.add_item_to_playlist(id, &tracks, None, OWNER))
        .await
        .expect("add");
    mixes.remove(playlist, "Four").await;
    mixes.scan().await;
    assert_eq!(mixes.members(playlist).await, ["One", "Two", "Three"]);
    if playlist == FOLDER {
        assert_eq!(mixes.listed().await, ["One", "Gone", "Two", "Three"]);
    }
}

/// A list put in the place of the file's own takes none of the file's other
/// entries; one the user only emptied still does.
#[rstest]
#[case::another_list(&["Four"], &["Four"], &["Four"])]
#[case::emptied(&[], &["Three", "Gone", "Four"], &["Three", "Four"])]
#[tokio::test]
async fn a_replaced_list_is_the_users(
    #[values(false, true)] had_none: bool,
    #[case] put: &[&str],
    #[case] listed: &[&str],
    #[case] later: &[&str],
) {
    let mixes = Mixes::new().await;
    mixes.later_is_scanned_alone().await;
    if had_none {
        mixes.replace(&[]).await;
    }
    mixes.replace(put).await;
    assert_eq!(mixes.listed().await, listed);
    mixes.scan().await;
    assert_eq!(mixes.members(FOLDER).await, later);
}

/// A member whose file was deleted leaves a gap in the list's positions.
#[rstest]
#[tokio::test]
async fn a_deleted_member_moves_no_entry(#[values(M3U, FOLDER)] playlist: &str) {
    let mixes = Mixes::new().await;
    std::fs::remove_file(mixes.path("One")).expect("delete");
    mixes.scan().await;
    assert_eq!(mixes.members(playlist).await, ["Two"]);
    assert_eq!(mixes.missing(playlist).await, [0, 0, 0]);
    mixes.later_arrives().await;
    assert_eq!(mixes.members(playlist).await, ["Three", "Four", "Two"]);
}

/// A locked playlist is not changed by a scan, and its file keeps the entries.
#[tokio::test]
async fn a_locked_playlist_stays_as_it_is() {
    let mixes = Mixes::new().await;
    let lock = |xml: String| xml.replace("<LockData>false", "<LockData>true");
    mixes.lab.file_is_newer(mixes.playlist(FOLDER), lock).await;
    mixes.scan().await;
    let id = mixes.playlist(FOLDER);
    assert!(fetch_item(&mixes.lab.db, id).await.is_locked);
    mixes.later_arrives().await;
    assert_eq!(mixes.members(FOLDER).await, ["One", "Two"]);
    assert_eq!(mixes.listed().await, ENTRIES);
}

/// `Gone` never becomes an item: no scan reads the playlists' files again for
/// it (they list `One` and `Two` the other way round by now, with the date and
/// size they had), and none writes anything.
#[tokio::test]
async fn an_entry_that_never_becomes_an_item_costs_no_read_and_no_write() {
    let mixes = Mixes::new().await;
    mixes.later_arrives().await;
    let files = mixes.files();
    for file in &files {
        let date = std::fs::metadata(file).and_then(|file| file.modified());
        let text = std::fs::read_to_string(file).expect("read");
        let swapped = text.replace("One.", "1.").replace("Two.", "One.");
        std::fs::write(file, swapped.replace("1.", "Two.")).expect("write");
        redate(file, date.expect("date"));
    }
    for (table, column) in [("BaseItems", "Name"), ("LinkedChildren", "ChildId")] {
        record_table_writes(&mixes.lab.db, table, &format!(r#"ROW."{column}""#)).await;
    }
    mixes.scan().await;
    assert_eq!(take_writes(&mixes.lab.db).await, []);
    for playlist in [M3U, FOLDER] {
        let members = mixes.members(playlist).await;
        assert_eq!(members, ["Three", "One", "Four", "Two"]);
    }

    // Changed, the files are read, and what they no longer name is forgotten.
    mixes.write(&["Two"]);
    for file in &files {
        redate(file, SystemTime::now() + Duration::from_secs(60));
    }
    mixes.scan().await;
    for playlist in [M3U, FOLDER] {
        assert_eq!(mixes.members(playlist).await, ["Two"]);
        assert!(mixes.missing(playlist).await.is_empty(), "{playlist}");
    }
}

/// A refresh that may leave a changed file unread (one without modes, `POST
/// /Items/{id}/Refresh`, reads none) adds nothing: the files, edited by hand,
/// no longer name `Three`, and the next scan must still read `playlist.xml`.
#[rstest]
#[case(MetadataRefreshMode::None)]
#[case(MetadataRefreshMode::ValidationOnly)]
#[tokio::test]
async fn an_edited_file_is_read_before_its_old_entries_join(#[case] mode: MetadataRefreshMode) {
    let mixes = Mixes::new().await;
    mixes.later_is_scanned_alone().await;
    let ago = |minutes: u64| SystemTime::now() - Duration::from_secs(60 * minutes);
    let id = mixes.playlist(FOLDER);
    let persistence = &mixes.lab.persistence;
    persistence
        .stamp_date_last_refreshed(&[id], ago(60).into())
        .await
        .expect("stamp");
    mixes.write(&["Four", "Two"]);
    for file in mixes.files() {
        redate(&file, ago(30));
    }
    let options = MetadataRefreshOptions {
        metadata_refresh_mode: mode,
        image_refresh_mode: mode,
        ..MetadataRefreshOptions::default()
    };
    let refresh = bounded(mixes.scanner.scan_with(None, &options));
    Box::pin(refresh).await.expect("refresh");
    let three = "Three".to_owned();
    for playlist in [M3U, FOLDER] {
        let members = mixes.members(playlist).await;
        assert!(!members.contains(&three), "{playlist}: {members:?}");
    }

    mixes.scan().await;
    let members = mixes.members(FOLDER).await;
    assert_eq!(members[..2], ["Four", "Two"]);
    assert!(!members.contains(&three), "{members:?}");
}

/// A scan hands on the time it started: the playlist is saved as of before the
/// tracks that scan stored.
#[tokio::test]
async fn a_scan_saves_the_playlist_as_of_its_start() {
    let mixes = Mixes::new().await;
    mixes.later_arrives().await;
    let members = mixes.members(FOLDER).await;
    assert_eq!(members, ["Three", "One", "Four", "Two"]);
    let mut saved = Vec::new();
    for item in [mixes.playlist(FOLDER), mixes.track("Three")] {
        saved.push(fetch_item(&mixes.lab.db, item).await.date_last_saved);
    }
    assert!(saved[0].is_some() && saved[0] < saved[1], "{saved:?}");
}

/// The playlist is saved as of the scan's start, before the scan looked at its
/// file, and never earlier than it was: a file changed during the scan is newer
/// than that save, so the next scan reads it.
#[rstest]
#[case::saved_before(-1, 0)]
#[case::saved_since(1, 1)]
#[tokio::test]
async fn joining_saves_the_playlist_as_of_the_scans_start(#[case] saved: i64, #[case] after: i64) {
    let mixes = Mixes::new().await;
    mixes.later_is_scanned_alone().await;
    let id = mixes.playlist(FOLDER);
    let start = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("date");
    let hours = |hours| start + chrono::TimeDelta::hours(hours);
    let persistence = &mixes.lab.persistence;
    persistence
        .stamp_date_last_refreshed(&[id], hours(saved))
        .await
        .expect("stamp");
    let missing = persistence.missing_playlist_entries(id).await;
    let found: Vec<_> = missing
        .expect("read")
        .into_iter()
        .map(|(_, entry)| (entry.clone(), entry.path))
        .collect();
    let added = persistence
        .add_missing_playlist_entries(id, &found, start)
        .await;
    assert!(added.expect("add"));
    let row = fetch_item(&mixes.lab.db, id).await;
    assert_eq!(row.date_last_saved, Some(hours(after)));
}

/// An entry stored in a form this version cannot read is lost alone, and the
/// log says so once.
#[tokio::test]
async fn an_unreadable_entry_costs_no_other() {
    let mixes = Mixes::new().await;
    let id = mixes.playlist(FOLDER);
    let row = fetch_item(&mixes.lab.db, id).await;
    let key = "FerrofinMissingEntries";
    let mut entries = parse_data(row.data.as_deref()).remove(key).expect("a key");
    let list = entries.as_array_mut().expect("a list");
    list.insert(1, json!({"Path": 7}));
    list.push(json!({}));
    let fields = serde_json::Map::from_iter([(key.to_owned(), entries)]);
    let persistence = &mixes.lab.persistence;
    persistence
        .merge_data_fields(id, &fields)
        .await
        .expect("store");

    let logs = CapturedLogs::default();
    {
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        assert_eq!(mixes.missing(FOLDER).await, [0, 1, 1]);
    }
    let logged = logs.text();
    assert_eq!(logged.matches("WARN").count(), 1, "{logged}");
    assert!(logged.contains(&guid_to_db(id)), "{logged}");

    mixes.remove(FOLDER, "One").await;
    assert_eq!(mixes.listed().await, ["Three", "Gone", "Four", "Two"]);
}

/// A full refresh, a library's or the playlist's own, reads the files again
/// whatever their dates and remembers the entries anew. One that comes to a
/// `playlist.xml` a killed server left out of date writes it instead
/// (gl-2318), with every entry.
#[rstest]
#[tokio::test]
async fn a_full_refresh_keeps_them(
    #[values(full_refresh(), replace_all())] options: MetadataRefreshOptions,
) {
    let mixes = Mixes::new().await;
    let refresh = || Box::pin(bounded(mixes.scanner.scan_with(None, &options)));
    refresh().await.expect("refresh");
    for playlist in [M3U, FOLDER] {
        assert_eq!(mixes.members(playlist).await, ["One", "Two"]);
        assert_eq!(mixes.missing(playlist).await, [0, 1, 1]);
    }

    let id = mixes.playlist(FOLDER);
    let providers = &mixes.lab.providers;
    bounded(providers.refresh_full_item(id, &options))
        .await
        .expect("refresh");
    assert_eq!(mixes.missing(FOLDER).await, [0, 1, 1]);
    assert_eq!(mixes.listed().await, ENTRIES);

    killed_before_the_file(&mixes.lab, id, Change::Rename).await;
    refresh().await.expect("refresh");
    assert_eq!(mixes.missing(FOLDER).await, [0, 1, 1]);
    assert_eq!(mixes.listed().await, ENTRIES);
}

fn redate(path: &Path, date: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(date))
        .expect("date");
}
