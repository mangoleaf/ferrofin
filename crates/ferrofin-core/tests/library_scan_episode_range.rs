//! An episode's number (`IndexNumber`) and range end (`IndexNumberEnd`, kept
//! in the `Data` blob) through a scan, as v12.2 sets them: from the file name
//! (`FillMissingEpisodeNumbersFromPath`), from a multi-episode NFO, whose
//! `<episodedetails>` blocks are sorted by episode number first (PR 17805),
//! and never ending before the episode starts
//! (`EpisodeMetadataService.BeforeSaveInternal`). And the air date and year of
//! an episode named by its date.

use std::path::Path;
use std::sync::Arc;

use ferrofin_core::item_type_lookup::ItemTypeLookup;
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinVirtualFolderManager,
    LibraryScanner,
};
use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_db::test_support::test_db;
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::persistence::ItemRepository;
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};

/// A one-episode show library holding `file`, with `nfo` beside it when
/// given, and a scanner over it. The Nfo saver is on, which only "Replace all
/// metadata" asks.
async fn episode_library(root: &Path, file: &str, nfo: Option<&str>) -> (LibraryScanner, Database) {
    episode_library_saving(root, file, nfo, &["Nfo"]).await
}

/// [`episode_library`] with the metadata savers `savers`.
async fn episode_library_saving(
    root: &Path,
    file: &str,
    nfo: Option<&str>,
    savers: &[&str],
) -> (LibraryScanner, Database) {
    let media = root.join("tv");
    let season = media.join("Show").join("Season 1");
    std::fs::create_dir_all(&season).expect("fixture dirs");
    std::fs::write(season.join(file), b"").expect("media file");
    if let Some(nfo) = nfo {
        let stem = Path::new(file).file_stem().expect("stem");
        std::fs::write(season.join(stem).with_extension("nfo"), nfo).expect("nfo");
    }

    let db = test_db().await;
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let vf: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(root.join("views")).with_item_store(persistence.clone()),
    );
    vf.add_virtual_folder(
        "Shows",
        Some(CollectionTypeOptions::tvshows),
        &LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            metadata_savers: Some(savers.iter().map(|&saver| saver.into()).collect()),
            ..LibraryOptions::default()
        },
    )
    .await
    .expect("add library");
    let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ItemTypeLookup::new()),
    ));
    let scanner = LibraryScanner::new(
        vf,
        Arc::new(ferrofin_core::file_system::FerrofinFileSystem::new()),
        persistence,
    )
    .with_items(items);
    (scanner, db)
}

/// The item refresh route's "Replace all metadata" over the library.
async fn replace_all(scanner: &LibraryScanner) {
    scanner
        .scan_with(
            None,
            &MetadataRefreshOptions::for_item_refresh(
                MetadataRefreshMode::FullRefresh,
                MetadataRefreshMode::FullRefresh,
                true,
                false,
                false,
            ),
        )
        .await
        .expect("replace all");
}

/// Leaves the scanned episode as a replacing refresh once did: without its
/// number and range end.
async fn erase_numbers(db: &Database) {
    sql::query(
        r#"UPDATE "BaseItems" SET "IndexNumber" = NULL,
                  "Data" = json_patch("Data", json_object('IndexNumberEnd', NULL))
           WHERE "Type" LIKE '%.Episode'"#,
    )
    .execute(db.writer())
    .await
    .expect("erase the numbers");
}

/// The scanned episode's name, `IndexNumber` and `Data.IndexNumberEnd`.
async fn episode(db: &Database) -> (String, Option<i64>, Option<i64>) {
    let (name, index, data): (String, Option<i64>, Option<String>) = sql::query_as(
        r#"SELECT "Name", "IndexNumber", "Data" FROM "BaseItems" WHERE "Type" LIKE '%.Episode'"#,
    )
    .fetch_one(db.pool())
    .await
    .expect("the episode was stored");
    let end = data
        .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
        .and_then(|d| d.get("IndexNumberEnd").and_then(serde_json::Value::as_i64));
    (name, index, end)
}

/// The scanned episode's air date and year.
async fn air_date(db: &Database) -> (Option<String>, Option<i64>) {
    sql::query_as(
        r#"SELECT substr("PremiereDate", 1, 10), "ProductionYear" FROM "BaseItems"
           WHERE "Type" LIKE '%.Episode'"#,
    )
    .fetch_one(db.pool())
    .await
    .expect("the episode was stored")
}

/// Stores `date` as the scanned episode's air date, with its year.
async fn set_air_date(db: &Database, date: Option<&str>) {
    let year: Option<i64> = date.map(|date| date[..4].parse().expect("a year"));
    sql::query(
        r#"UPDATE "BaseItems" SET "PremiereDate" = ?1, "ProductionYear" = ?2
           WHERE "Type" LIKE '%.Episode'"#,
    )
    .bind(date)
    .bind(year)
    .execute(db.writer())
    .await
    .expect("set the air date");
}

/// Sonarr writes a multi-episode NFO highest episode first; the episode is
/// still the range 1..2, its title and synopsis in ascending order.
#[tokio::test]
async fn a_reversed_multi_episode_nfo_is_stored_in_ascending_order() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let nfo = "<episodedetails><title>Rising (2)</title><season>1</season><episode>2</episode></episodedetails>\n\
               <episodedetails><title>Rising (1)</title><season>1</season><episode>1</episode></episodedetails>";
    let (scanner, db) = episode_library(tmp.path(), "Show S01E01.mkv", Some(nfo)).await;
    scanner.scan_all().await.expect("scan");

    assert_eq!(
        episode(&db).await,
        ("Rising (1) / Rising (2)".to_owned(), Some(1), Some(2))
    );
}

/// An NFO whose range ends before the episode starts loses the end on save
/// (the scan's BeforeSave step); the episode number stays.
#[tokio::test]
async fn an_nfo_range_ending_before_the_episode_is_discarded() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let nfo = "<episodedetails><title>Late</title><season>1</season>\
               <episode>2</episode><episodenumberend>1</episodenumberend></episodedetails>";
    let (scanner, db) = episode_library(tmp.path(), "Show S01E02.mkv", Some(nfo)).await;
    scanner.scan_all().await.expect("scan");

    assert_eq!(episode(&db).await, ("Late".to_owned(), Some(2), None));
}

/// A stored range ending before the episode starts (an adopted row: the
/// guard only arrived in 12.2) is cleared by the next scan, which refreshes
/// the unchanged episode as upstream's does and saves the cleared value.
#[tokio::test]
async fn a_rescan_clears_a_stored_range_ending_before_the_episode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (scanner, db) = episode_library(tmp.path(), "Show S01E02.mkv", None).await;
    scanner.scan_all().await.expect("first scan");
    sql::query(
        r#"UPDATE "BaseItems" SET "Data" = json_set(COALESCE("Data", '{}'), '$.IndexNumberEnd', 1)
           WHERE "Type" LIKE '%.Episode'"#,
    )
    .execute(db.writer())
    .await
    .expect("plant an inverted range");
    assert_eq!(episode(&db).await.2, Some(1));

    scanner.scan_all().await.expect("rescan");

    assert_eq!(
        episode(&db).await,
        ("Show S01E02".to_owned(), Some(2), None)
    );
}

/// A double-episode file with no NFO is the range its name gives, as
/// upstream's `FillMissingEpisodeNumbersFromPath` sets it.
#[tokio::test]
async fn a_multi_episode_file_name_is_stored_as_a_range() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (scanner, db) = episode_library(tmp.path(), "Show S01E01-E02.mkv", None).await;
    scanner.scan_all().await.expect("scan");

    let (_, index, end) = episode(&db).await;
    assert_eq!((index, end), (Some(1), Some(2)));
}

/// Upstream fills the range from the name before the providers run and
/// lets an NFO's replace it, so an NFO range beats the file name's, and an
/// NFO without one leaves the name's.
#[rstest::rstest]
#[case::nfo_range(
    "<episodedetails><title>T</title><episode>1</episode><episodenumberend>3</episodenumberend></episodedetails>",
    Some(3)
)]
#[case::nfo_without_range(
    "<episodedetails><title>T</title><episode>1</episode></episodedetails>",
    Some(2)
)]
#[tokio::test]
async fn an_nfo_range_beats_the_file_names(#[case] nfo: &str, #[case] expected: Option<i64>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (scanner, db) = episode_library(tmp.path(), "Show S01E01-E02.mkv", Some(nfo)).await;
    scanner.scan_all().await.expect("scan");

    assert_eq!(episode(&db).await.2, expected);
}

/// An inverted name ("S01E05-E03") is no range: the episode is 5, and the
/// end is dropped wherever it came from.
#[tokio::test]
async fn an_inverted_file_name_range_is_no_range() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (scanner, db) = episode_library(tmp.path(), "Show S01E05-E03.mkv", None).await;
    scanner.scan_all().await.expect("scan");

    let (_, index, end) = episode(&db).await;
    assert_eq!((index, end), (Some(5), None));
}

/// "Replace all metadata" on a stored episode whose NFO exists: the path
/// re-sets the range (here to nothing, the name has none) before the
/// providers run, the stored range goes with it, and the NFO is not read,
/// because a metadata saver (the library names Nfo) will rewrite it. Upstream
/// `MetadataService.RefreshWithProviders`: "Do not execute local providers
/// if we are identifying or replacing with local metadata saving enabled".
#[tokio::test]
async fn replace_all_takes_the_names_range_not_the_stored_or_the_nfos() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let nfo = "<episodedetails><title>T</title><episode>3</episode>\
               <episodenumberend>4</episodenumberend></episodedetails>";
    let (scanner, db) = episode_library(tmp.path(), "Show S01E03.mkv", Some(nfo)).await;
    scanner.scan_all().await.expect("first scan");
    sql::query(
        r#"UPDATE "BaseItems" SET "Data" = json_set(COALESCE("Data", '{}'), '$.IndexNumberEnd', 5)
           WHERE "Type" LIKE '%.Episode'"#,
    )
    .execute(db.writer())
    .await
    .expect("plant a stored range");

    replace_all(&scanner).await;

    let (_, index, end) = episode(&db).await;
    assert_eq!((index, end), (Some(3), None));
}

/// An NFO that names no episode number.
const NUMBERLESS_NFO: &str = "<episodedetails><title>T</title></episodedetails>";

/// "Replace all metadata" answered by an NFO without a number (as by the
/// probe alone) leaves an episode the number and range end its first scan
/// gave it, where Jellyfin's merge erases both. One an earlier refresh erased
/// comes back with it. An NFO's own number still wins.
#[rstest::rstest]
#[case::numbered("Show S01E03.mkv", NUMBERLESS_NFO, (Some(3), None))]
#[case::range("Show S01E01-E02.mkv", NUMBERLESS_NFO, (Some(1), Some(2)))]
#[case::nfo_number(
    "Show S01E03.mkv",
    "<episodedetails><title>T</title><episode>7</episode></episodedetails>",
    (Some(7), None)
)]
#[case::nfo_number_past_the_files_range(
    "Show S01E01-E02.mkv",
    "<episodedetails><title>T</title><episode>7</episode></episodedetails>",
    (Some(7), None)
)]
#[case::nfo_range(
    "Show S01E01-E02.mkv",
    "<episodedetails><title>T</title><episode>1</episode><episodenumberend>3</episodenumberend></episodedetails>",
    (Some(1), Some(3))
)]
#[case::by_date("Show 2024-03-01.mkv", NUMBERLESS_NFO, (None, None))]
#[case::unnumbered("Pilot.mkv", NUMBERLESS_NFO, (None, None))]
#[tokio::test]
async fn replace_all_keeps_the_number_a_first_scan_gives(
    #[case] file: &str,
    #[case] nfo: &str,
    #[case] expected: (Option<i64>, Option<i64>),
) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (scanner, db) = episode_library_saving(tmp.path(), file, Some(nfo), &[]).await;
    let numbers = async || {
        let (_, index, end) = episode(&db).await;
        (index, end)
    };
    scanner.scan_all().await.expect("first scan");
    assert_eq!(numbers().await, expected, "the first scan");

    replace_all(&scanner).await;
    assert_eq!(numbers().await, expected, "replaced");

    erase_numbers(&db).await;
    replace_all(&scanner).await;
    assert_eq!(numbers().await, expected, "replaced again");
}

/// A number given to an episode whose name has none stays: nothing names
/// another one.
#[tokio::test]
async fn replace_all_keeps_a_number_the_file_name_cannot_give() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (scanner, db) =
        episode_library_saving(tmp.path(), "Pilot.mkv", Some(NUMBERLESS_NFO), &[]).await;
    scanner.scan_all().await.expect("first scan");
    sql::query(r#"UPDATE "BaseItems" SET "IndexNumber" = 4 WHERE "Type" LIKE '%.Episode'"#)
        .execute(db.writer())
        .await
        .expect("edit the number");

    replace_all(&scanner).await;
    assert_eq!(episode(&db).await.1, Some(4));
}

/// In a series numbered `absolute`, "Replace all metadata" keeps the number
/// of an episode too, and gives back one an earlier refresh erased; a locked
/// episode stays as it is.
#[rstest::rstest]
#[case::absolute_name("Show - 012.mkv")]
#[case::season_and_episode_name("Show S01E12.mkv")]
#[tokio::test]
async fn replace_all_keeps_an_absolute_series_episode_number(#[case] file: &str) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (scanner, db) = episode_library_saving(tmp.path(), file, Some(NUMBERLESS_NFO), &[]).await;
    std::fs::write(
        tmp.path().join("tv/Show/tvshow.nfo"),
        "<tvshow><title>Show</title><displayorder>absolute</displayorder></tvshow>",
    )
    .expect("series nfo");
    scanner.scan_all().await.expect("first scan");
    assert_eq!(episode(&db).await.1, Some(12), "the first scan");

    replace_all(&scanner).await;
    assert_eq!(episode(&db).await.1, Some(12), "replaced");

    erase_numbers(&db).await;
    sql::query(r#"UPDATE "BaseItems" SET "IsLocked" = 1 WHERE "Type" LIKE '%.Episode'"#)
        .execute(db.writer())
        .await
        .expect("lock the episode");
    replace_all(&scanner).await;
    assert_eq!(
        episode(&db).await.1,
        None,
        "a locked episode stays as it is"
    );

    sql::query(r#"UPDATE "BaseItems" SET "IsLocked" = 0 WHERE "Type" LIKE '%.Episode'"#)
        .execute(db.writer())
        .await
        .expect("unlock the episode");
    replace_all(&scanner).await;
    assert_eq!(episode(&db).await.1, Some(12), "replaced again");
}

/// A first scan gives an episode named by its date the air date and year of
/// its file name, and so does "Replace all metadata", whatever it was stored
/// with since, where Jellyfin's merge erases both. What an NFO names still
/// wins, and no other name gives a date.
#[rstest::rstest]
#[case::by_date("Show 2024-03-01.mkv", "", (Some("2024-03-01"), Some(2024)))]
#[case::nfo_date(
    "Show 2024-03-01.mkv",
    "<aired>2023-12-31</aired>",
    (Some("2023-12-31"), Some(2023))
)]
#[case::nfo_year("Show 2024-03-01.mkv", "<year>2023</year>", (Some("2024-03-01"), Some(2023)))]
#[case::numbered("Show S01E03.mkv", "", (None, None))]
#[tokio::test]
async fn replace_all_takes_the_air_date_from_the_file_name(
    #[case] file: &str,
    #[case] nfo: &str,
    #[case] (date, year): (Option<&str>, Option<i64>),
    #[values("aired", "absolute")] order: &str,
) {
    let expected = (date.map(str::to_owned), year);
    let tmp = tempfile::tempdir().expect("tempdir");
    let nfo = format!("<episodedetails><title>T</title>{nfo}</episodedetails>");
    let (scanner, db) = episode_library_saving(tmp.path(), file, Some(&nfo), &[]).await;
    std::fs::write(
        tmp.path().join("tv/Show/tvshow.nfo"),
        format!("<tvshow><title>Show</title><displayorder>{order}</displayorder></tvshow>"),
    )
    .expect("series nfo");
    scanner.scan_all().await.expect("first scan");
    assert_eq!(air_date(&db).await, expected, "the first scan");

    replace_all(&scanner).await;
    assert_eq!(air_date(&db).await, expected, "replaced");

    for stored in [None, Some("2020-05-05 00:00:00")] {
        set_air_date(&db, stored).await;
        replace_all(&scanner).await;
        assert_eq!(air_date(&db).await, expected, "stored {stored:?}, replaced");
    }
}

/// A locked episode keeps the air date it has, also none.
#[rstest::rstest]
#[case::none(None)]
#[case::another(Some("2020-05-05 00:00:00"))]
#[tokio::test]
async fn replace_all_leaves_a_locked_episodes_air_date(#[case] stored: Option<&str>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (scanner, db) =
        episode_library_saving(tmp.path(), "Show 2024-03-01.mkv", Some(NUMBERLESS_NFO), &[]).await;
    scanner.scan_all().await.expect("first scan");
    set_air_date(&db, stored).await;
    sql::query(r#"UPDATE "BaseItems" SET "IsLocked" = 1 WHERE "Type" LIKE '%.Episode'"#)
        .execute(db.writer())
        .await
        .expect("lock the episode");
    let before = air_date(&db).await;

    replace_all(&scanner).await;
    assert_eq!(air_date(&db).await, before);
}
