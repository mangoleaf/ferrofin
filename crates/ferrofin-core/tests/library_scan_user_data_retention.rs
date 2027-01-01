//! Where the scanner's row reshaping (PLAN_ITEM_FILE_DELETION: folds,
//! rip/set exclusions, released versions) meets user-data retention
//! (`docs/reviews/user-data-retention.md`): every path that removes a row
//! keeps its users' history exactly once.
//!
//! - A fold (`merge_one`) MOVES the loser's history onto the kept row —
//!   upstream's best-of-duplicates rule per (user, key) — so nothing is
//!   detached to the placeholder or snapshotted: a later recovery pass can
//!   never resurrect a second copy. Each user's rows of the kept row then
//!   agree with the one its DTO reads, so its lists say what its DTO says.
//! - A row a rip swallows is pruned through `delete_items`, which detaches
//!   its history; the file coming back at its path recovers it.
//! - A part or version released from a pruned owner keeps its row, and so
//!   its history in place; only the pruned owner's history is detached.
//! - A deletion while a scan runs detaches history the next scan gives back.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id, stored_type_name};
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinServerApplicationPaths,
    FerrofinServerConfigurationManager, FerrofinUserDataManager, FerrofinVirtualFolderManager,
    LibraryScanner, ScanCancel, ScanRun,
};
use ferrofin_db::Database;
use ferrofin_db::PLACEHOLDER_ITEM_ID;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::test_db;
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::library::{ScanTarget, UserDataManager as _, VirtualFolderManager};
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRepository as _};
use ferrofin_traits::providers::MetadataRefreshOptions;
use rstest::rstest;
use uuid::Uuid;

/// One movie library over a temporary media folder, scanned by a real
/// scanner.
struct Fixture {
    _tmp: tempfile::TempDir,
    media: PathBuf,
    db: Database,
    store: Arc<FerrofinItemPersistenceService>,
    vf: Arc<dyn VirtualFolderManager>,
    repo: Arc<FerrofinItemRepository>,
    scanner: LibraryScanner,
}

impl Fixture {
    async fn movies(files: &[&str]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        for file in files {
            let path = media.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"").unwrap();
        }
        let db = test_db().await;
        let store = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("views"))
                .with_item_store(store.clone()),
        );
        vf.add_virtual_folder(
            "Library",
            Some(CollectionTypeOptions::movies),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: media.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .unwrap();
        let repo = Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        ));
        let scanner = Self::scanner_over(&vf, &store, &repo);
        Self {
            _tmp: tmp,
            media,
            db,
            store,
            vf,
            repo,
            scanner,
        }
    }

    fn scanner_over(
        vf: &Arc<dyn VirtualFolderManager>,
        store: &Arc<FerrofinItemPersistenceService>,
        repo: &Arc<FerrofinItemRepository>,
    ) -> LibraryScanner {
        LibraryScanner::new(
            Arc::clone(vf),
            Arc::new(FerrofinFileSystem::new()),
            store.clone(),
        )
        .with_items(repo.clone())
    }

    /// The scanner a restarted server builds over the same database.
    fn restarted_scanner(&self) -> LibraryScanner {
        Self::scanner_over(&self.vf, &self.store, &self.repo)
    }

    fn path(&self, relative: &str) -> String {
        self.media.join(relative).to_string_lossy().into_owned()
    }

    fn id(&self, kind: BaseItemKind, relative: &str) -> Uuid {
        derive_item_id(kind, &self.path(relative)).unwrap()
    }

    async fn row(&self, relative: &str) -> BaseItemEntity {
        sql::query_as(r#"SELECT * FROM "BaseItems" WHERE "Path" = ?"#)
            .bind(self.path(relative))
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    async fn rows_at(&self, relative: &str) -> i64 {
        sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Path" = ?"#)
            .bind(self.path(relative))
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    /// Stores the row an older scan made of the file at `relative` — a
    /// `Movie` of its own — shaped from `like`; returns its id.
    async fn older_movie(&self, like: &BaseItemEntity, relative: &str) -> Uuid {
        let id = self.id(BaseItemKind::Movie, relative);
        let mut older = like.clone();
        older.id = guid_to_db(id);
        stored_type_name(BaseItemKind::Movie)
            .unwrap()
            .clone_into(&mut older.type_);
        older.path = Some(self.path(relative));
        older.name = Some(relative.rsplit('/').next().unwrap().to_owned());
        older.sort_name = None;
        older.presentation_unique_key = None;
        older.owner_id = None;
        older.is_folder = false;
        older.data = Some(r#"{"VideoType":"VideoFile"}"#.to_owned());
        self.store.save_items(&[older]).await.unwrap();
        id
    }

    /// Every user-data row of `user`: (item, key, play count, ticks,
    /// retention date), sorted.
    async fn user_data(&self, user: Uuid) -> Vec<UserDataRow> {
        sql::query_as(
            r#"SELECT "ItemId", "CustomDataKey", "PlayCount", "PlaybackPositionTicks",
                      "RetentionDate"
               FROM "UserData" WHERE "UserId" = ?1 ORDER BY "ItemId", "CustomDataKey""#,
        )
        .bind(guid_to_db(user))
        .fetch_all(self.db.pool())
        .await
        .unwrap()
    }

    /// The retention snapshots taken of item `id`.
    async fn snapshots_of(&self, id: Uuid) -> i64 {
        sql::query_scalar(
            r#"SELECT COUNT(*) FROM "FerrofinUserDataRetentionSnapshots" WHERE "ItemId" = ?1"#,
        )
        .bind(guid_to_db(id))
        .fetch_one(self.db.pool())
        .await
        .unwrap()
    }

    async fn all_snapshots(&self) -> i64 {
        sql::query_scalar(r#"SELECT COUNT(*) FROM "FerrofinUserDataRetentionSnapshots""#)
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }
}

/// (item, key, play count, ticks, retention date).
type UserDataRow = (String, String, i32, i64, Option<String>);

async fn seed_user(db: &Database) -> Uuid {
    let user = Uuid::new_v4();
    sql::query(
        r#"INSERT INTO "Users"
           ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
            "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
            "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
            "MaxActiveSessions", "MustUpdatePassword",
            "PasswordResetProviderId", "PlayDefaultAudioTrack",
            "RememberAudioSelections", "RememberSubtitleSelections",
            "RowVersion", "SubtitleMode", "SyncPlayAccess", "Username", "NormalizedUsername")
           VALUES (?1, '', 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, '', 1, 1, 1, 0, 0, 0, ?2, upper(?2))"#,
    )
    .bind(guid_to_db(user))
    .bind(user.simple().to_string())
    .execute(db.writer())
    .await
    .unwrap();
    user
}

/// `user` played item `id` `count` times, last on `date`, stopping at
/// `ticks` — under the item's own guid key, as `UserDataManager` keys it.
async fn play(db: &Database, id: Uuid, user: Uuid, count: i64, ticks: i64, date: &str) {
    sql::query(
        r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
           "PlayCount", "PlaybackPositionTicks", "Played", "LastPlayedDate")
           VALUES (?1, ?2, ?3, 0, ?4, ?5, 1, ?6)"#,
    )
    .bind(guid_to_db(id))
    .bind(guid_to_db(user))
    .bind(id.to_string())
    .bind(count)
    .bind(ticks)
    .bind(format!("{date} 00:00:00.0000000"))
    .execute(db.writer())
    .await
    .unwrap();
}

/// A rip's older per-file row folds into the rip (`merge_one`): each user's
/// history lands on the rip exactly once — the loser's where it was played
/// later, the rip's where it was, the loser's alone where the rip had none
/// — and nothing is detached or snapshotted, so the scan's recovery pass
/// (and every later one) has no second copy to bring back.
#[tokio::test]
async fn a_folds_loser_history_moves_once_and_is_never_detached() {
    const VOB: &str = "Alien (1979)/VTS_01_1.VOB";
    let f = Fixture::movies(&["Alien (1979)/VIDEO_TS.IFO", VOB]).await;
    f.scanner.scan_all().await.unwrap();
    let rip = f.row("Alien (1979)").await;
    let rip_id = Uuid::parse_str(&rip.id).unwrap();
    let loser = f.older_movie(&rip, VOB).await;
    // Loser played later: its history wins.
    let later = seed_user(&f.db).await;
    play(&f.db, rip_id, later, 1, 10, "2026-01-01").await;
    play(&f.db, loser, later, 5, 42, "2026-06-01").await;
    // Rip played later: the rip's stays.
    let earlier = seed_user(&f.db).await;
    play(&f.db, rip_id, earlier, 7, 70, "2026-09-01").await;
    play(&f.db, loser, earlier, 2, 20, "2026-02-01").await;
    // Only the loser was played: it moves.
    let only = seed_user(&f.db).await;
    play(&f.db, loser, only, 3, 33, "2026-03-01").await;

    f.scanner.scan_all().await.unwrap();
    assert_eq!(f.rows_at(VOB).await, 0, "the older row folded");
    let on_rip = |count, ticks| vec![(rip.id.clone(), rip_id.to_string(), count, ticks, None)];
    assert_eq!(f.user_data(later).await, on_rip(5, 42));
    assert_eq!(f.user_data(earlier).await, on_rip(7, 70));
    assert_eq!(f.user_data(only).await, on_rip(3, 33));
    assert_eq!(f.all_snapshots().await, 0, "a fold detaches nothing");

    // Quiet rescans neither duplicate nor lose it.
    f.scanner.scan_all().await.unwrap();
    assert_eq!(f.user_data(later).await, on_rip(5, 42));
    assert_eq!(f.user_data(only).await, on_rip(3, 33));
}

/// Lets `user` see every library (`EnableAllFolders`): a user with no
/// `Permissions` row sees none, so no list would hold anything.
async fn grant_all_folders(db: &Database, user: Uuid) {
    sql::query(
        r#"INSERT INTO "Permissions" ("Kind", "RowVersion", "UserId", "Value")
           VALUES (?1, 1, ?2, 1)"#,
    )
    .bind(i32::from(
        ferrofin_db::enums::PermissionKind::EnableAllFolders,
    ))
    .bind(guid_to_db(user))
    .execute(db.writer())
    .await
    .unwrap();
}

/// The user data manager over the fixture's database, with a stock
/// configuration kept in `config`.
async fn user_data_manager(f: &Fixture, config: &std::path::Path) -> FerrofinUserDataManager {
    let paths = Arc::new(FerrofinServerApplicationPaths::new(
        config.join("program"),
        config.join("log"),
        config.join("config"),
        config.join("cache"),
        config.join("web"),
    ));
    let config = FerrofinServerConfigurationManager::load(paths)
        .await
        .unwrap();
    FerrofinUserDataManager::new(
        f.db.clone(),
        Arc::new(config) as Arc<dyn ServerConfigurationManager>,
    )
}

/// Whether item `id` is in `user`'s Played, Favorites and Continue Watching
/// lists (the `IsPlayed`, `IsFavorite` and `IsResumable` filters), and what
/// its DTO says of each: played, a favourite, a resume position.
async fn lists_and_dto(
    f: &Fixture,
    users: &FerrofinUserDataManager,
    id: Uuid,
    user: Uuid,
) -> ([bool; 3], [bool; 3]) {
    let entity: UserEntity = sql::query_as(r#"SELECT * FROM "Users" WHERE "Id" = ?1"#)
        .bind(guid_to_db(user))
        .fetch_one(f.db.pool())
        .await
        .unwrap();
    let entity = Arc::new(entity);
    let mut lists = [false; 3];
    for (listed, filter) in lists.iter_mut().zip([
        InternalItemsQuery {
            is_played: Some(true),
            ..InternalItemsQuery::default()
        },
        InternalItemsQuery {
            is_favorite: Some(true),
            ..InternalItemsQuery::default()
        },
        InternalItemsQuery {
            is_resumable: Some(true),
            ..InternalItemsQuery::default()
        },
    ]) {
        let filter = InternalItemsQuery {
            user: Some(Arc::clone(&entity)),
            ..filter
        };
        *listed = f.repo.get_item_ids(&filter).await.unwrap().contains(&id);
    }
    let dto = users.get_user_data_dto(id, user).await.unwrap().unwrap();
    (
        lists,
        [dto.played, dto.is_favorite, dto.playback_position_ticks > 0],
    )
}

/// A fold resolves history per key, so the rip can come out of it with a
/// user's rows disagreeing: its own guid-keyed row half-watched and the older
/// row's play (and favourite) under a provider key the rip does not report,
/// or the other way round. The rip's DTO reads its guid-keyed row (it has no
/// provider ids), and the list filters match any row, so it would sit in a
/// list its DTO contradicts. The fold brings each user's rows into agreement
/// with the one the DTO reads, deleting none; a quiet rescan changes nothing.
#[tokio::test]
async fn a_fold_leaves_the_kept_rows_lists_agreeing_with_its_dto() {
    const VOB: &str = "Alien (1979)/VTS_01_1.VOB";
    const IMDB: &str = "tt0078748";
    let f = Fixture::movies(&["Alien (1979)/VIDEO_TS.IFO", VOB]).await;
    f.scanner.scan_all().await.unwrap();
    let rip = f.row("Alien (1979)").await;
    let rip_id = Uuid::parse_str(&rip.id).unwrap();
    let loser = f.older_movie(&rip, VOB).await;
    let own_key = rip_id.to_string();
    let own = own_key.as_str();
    let (resuming, finished) = (seed_user(&f.db).await, seed_user(&f.db).await);
    // (user, item, key, favourite, played, play count, ticks, the month of
    // 2026 it was last played)
    for (user, item, key, favourite, played, count, ticks, month) in [
        // Half-watched on the rip; played and a favourite on the older row.
        (resuming, rip_id, own, false, false, 1, 42, 6),
        (resuming, loser, IMDB, true, true, 2, 0, 1),
        // Played on the rip; half-watched on the older row.
        (finished, rip_id, own, false, true, 1, 0, 6),
        (finished, loser, IMDB, false, false, 1, 300, 1),
    ] {
        sql::query(
            r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
               "Played", "PlayCount", "PlaybackPositionTicks", "LastPlayedDate")
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
        )
        .bind(guid_to_db(item))
        .bind(guid_to_db(user))
        .bind(key)
        .bind(favourite)
        .bind(played)
        .bind(count)
        .bind(ticks)
        .bind(format!("2026-{month:02}-01 00:00:00.0000000"))
        .execute(f.db.writer())
        .await
        .unwrap();
    }

    f.scanner.scan_all().await.unwrap();
    assert_eq!(f.rows_at(VOB).await, 0, "the older row folded");
    let config = tempfile::tempdir().unwrap();
    let users = user_data_manager(&f, config.path()).await;
    let expected = [
        (resuming, [false, false, true]),
        (finished, [true, false, false]),
    ];
    for (user, dto) in expected {
        grant_all_folders(&f.db, user).await;
        assert_eq!(
            lists_and_dto(&f, &users, rip_id, user).await,
            (dto, dto),
            "lists, then DTO: played, favourite, resumable"
        );
        let rows = user_fields(&f.db, user).await;
        let keys: Vec<&str> = rows.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, [own, IMDB], "no row is deleted");
        assert_eq!(rows[0].1, rows[1].1, "the rows agree");
    }

    let before = [
        user_fields(&f.db, resuming).await,
        user_fields(&f.db, finished).await,
    ];
    f.scanner.scan_all().await.unwrap();
    assert_eq!(
        [
            user_fields(&f.db, resuming).await,
            user_fields(&f.db, finished).await
        ],
        before,
        "a quiet rescan changes nothing"
    );
    for (user, dto) in expected {
        assert_eq!(lists_and_dto(&f, &users, rip_id, user).await, (dto, dto));
    }
}

/// Every `UserData` row of `user`: its key and its nine user fields as one
/// text, sorted by item and key.
async fn user_fields(db: &Database, user: Uuid) -> Vec<(String, String)> {
    type Row = (
        String,
        Option<i32>,
        bool,
        Option<String>,
        Option<bool>,
        i64,
        i32,
        bool,
        Option<f64>,
        Option<i32>,
    );
    let rows: Vec<Row> = sql::query_as(
        r#"SELECT "CustomDataKey", "AudioStreamIndex", "IsFavorite", "LastPlayedDate", "Likes",
             "PlaybackPositionTicks", "PlayCount", "Played", "Rating", "SubtitleStreamIndex"
           FROM "UserData" WHERE "UserId" = ?1 ORDER BY "ItemId", "CustomDataKey""#,
    )
    .bind(guid_to_db(user))
    .fetch_all(db.pool())
    .await
    .unwrap();
    // The key leaves the row first, so the text is the nine fields alone.
    rows.into_iter()
        .map(|mut row| (std::mem::take(&mut row.0), format!("{row:?}")))
        .collect()
}

/// A row a rip swallows (a loose video beside its `VIDEO_TS`) is pruned
/// through `delete_items`: its history is detached to the placeholder with
/// a retention date and a source snapshot. When the rip goes and the file
/// resolves at its path again, the next scan recovers it onto the same id
/// and consumes the snapshot.
#[tokio::test]
async fn a_rip_swallowed_rows_history_is_detached_and_recovered() {
    const LOOSE: &str = "Alien (1979)/Director Commentary.mkv";
    let f = Fixture::movies(&["Alien (1979)/VIDEO_TS/VTS_01_1.VOB", LOOSE]).await;
    f.scanner.scan_all().await.unwrap();
    assert_eq!(f.rows_at(LOOSE).await, 0, "nothing below a rip resolves");
    let rip = f.row("Alien (1979)").await;
    let loose = f.older_movie(&rip, LOOSE).await;
    let user = seed_user(&f.db).await;
    play(&f.db, loose, user, 3, 33, "2026-03-01").await;

    f.scanner.scan_all().await.unwrap();
    assert_eq!(f.rows_at(LOOSE).await, 0, "the swallowed row is pruned");
    let detached = f.user_data(user).await;
    assert_eq!(detached.len(), 1, "{detached:?}");
    let (item, key, count, ticks, retained) = &detached[0];
    assert_eq!(
        (item.as_str(), key.as_str(), *count, *ticks),
        (PLACEHOLDER_ITEM_ID, loose.to_string().as_str(), 3, 33)
    );
    assert!(retained.is_some(), "detached with a retention date");
    assert_eq!(f.snapshots_of(loose).await, 1);

    // The rip goes; the loose file is a movie of its own at the same path.
    std::fs::remove_dir_all(f.media.join("Alien (1979)").join("VIDEO_TS")).unwrap();
    f.scanner.scan_all().await.unwrap();
    assert_eq!(f.row(LOOSE).await.id, guid_to_db(loose), "the same id");
    assert_eq!(
        f.user_data(user).await,
        vec![(guid_to_db(loose), loose.to_string(), 3, 33, None)],
        "recovered once, the placeholder copy consumed"
    );
    assert_eq!(f.snapshots_of(loose).await, 0, "the snapshot is consumed");
}

/// A part whose owner a scan prunes without planning it is released
/// (`release_owned_versions`), not deleted: its history stays on its row,
/// attached and un-snapshotted, while the pruned owner's own history is
/// detached for recovery. The full rescan after keeps both as they are.
#[tokio::test]
async fn a_released_version_keeps_its_history_attached() {
    let f = Fixture::movies(&["A/Film cd1.mkv", "A/Film cd2.mkv", "B/Other.mkv"]).await;
    f.scanner.scan_all().await.unwrap();
    let primary = f.row("A/Film cd1.mkv").await;
    let primary_id = Uuid::parse_str(&primary.id).unwrap();
    let other = f.row("B/Other.mkv").await;
    let other_id = Uuid::parse_str(&other.id).unwrap();
    // The owned row is elsewhere: no walk of `A` plans it.
    sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2, "PrimaryVersionId" = ?2 WHERE "Id" = ?1"#)
        .bind(&other.id)
        .bind(&primary.id)
        .execute(f.db.writer())
        .await
        .unwrap();
    sql::query(
        r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
           VALUES (?1, 0, ?2, 2)"#,
    )
    .bind(&primary.id)
    .bind(&other.id)
    .execute(f.db.writer())
    .await
    .unwrap();
    let user = seed_user(&f.db).await;
    play(&f.db, other_id, user, 4, 44, "2026-04-01").await;
    play(&f.db, primary_id, user, 1, 11, "2026-01-01").await;

    std::fs::remove_file(f.path("A/Film cd1.mkv")).unwrap();
    f.scanner.scan_paths(&[f.path("A")]).await.unwrap();
    assert_eq!(f.rows_at("A/Film cd1.mkv").await, 0, "the owner is pruned");
    assert_eq!(f.row("B/Other.mkv").await.owner_id, None, "released");
    let expected = vec![
        (
            PLACEHOLDER_ITEM_ID.to_owned(),
            primary_id.to_string(),
            1,
            11,
        ),
        (other.id.clone(), other_id.to_string(), 4, 44),
    ];
    let shape = |rows: Vec<UserDataRow>| {
        rows.into_iter()
            .map(|(item, key, count, ticks, retained)| {
                // Only the pruned owner's copy carries a retention date.
                assert_eq!(retained.is_some(), item == PLACEHOLDER_ITEM_ID);
                (item, key, count, ticks)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shape(f.user_data(user).await), expected);
    assert_eq!(
        f.snapshots_of(other_id).await,
        0,
        "the version kept its row"
    );
    assert_eq!(f.snapshots_of(primary_id).await, 1);

    f.scanner.scan_all().await.unwrap();
    assert_eq!(shape(f.user_data(user).await), expected);
}

/// `user`'s history rows on item `id`: (key, play count), sorted.
async fn history_on(f: &Fixture, id: &str, user: Uuid) -> Vec<(String, i32)> {
    f.user_data(user)
        .await
        .into_iter()
        .filter(|(item, ..)| item == id)
        .map(|(_, key, count, ..)| (key, count))
        .collect()
}

/// The full recovery sweep after a scan exists for pairs the scan's own
/// saves could not match. A watcher or item scan that detached nothing
/// since the last sweep has none to find, so it skips the sweep: a
/// destination whose keys changed outside a scan meanwhile is recovered by
/// the next library validation, which always sweeps.
#[tokio::test]
async fn a_touched_scan_detaching_nothing_leaves_recovery_to_the_next_full_scan() {
    let f = Fixture::movies(&["A/Alpha.mkv", "B/Beta.mkv", "C/Gamma.mkv"]).await;
    f.scanner.scan_all().await.unwrap();
    let alpha = f.row("A/Alpha.mkv").await;
    let alpha_id = Uuid::parse_str(&alpha.id).unwrap();
    f.store
        .save_provider_id(alpha_id, "Tmdb", "603")
        .await
        .unwrap();
    let user = seed_user(&f.db).await;
    play(&f.db, alpha_id, user, 3, 33, "2026-03-01").await;

    // The file goes: a watcher scan prunes it and detaches its history,
    // with no destination for it yet.
    std::fs::remove_file(f.path("A/Alpha.mkv")).unwrap();
    f.scanner.scan_paths(&[f.path("A")]).await.unwrap();
    assert_eq!(f.snapshots_of(alpha_id).await, 1, "detached for recovery");

    // Another film takes its TMDB id outside any scan (an edit, no save
    // through the scan's reattach).
    let beta = f.row("B/Beta.mkv").await;
    let beta_id = Uuid::parse_str(&beta.id).unwrap();
    f.store
        .save_provider_id(beta_id, "Tmdb", "603")
        .await
        .unwrap();

    // An unrelated watcher scan that detaches nothing does not sweep.
    f.scanner.scan_paths(&[f.path("C")]).await.unwrap();
    assert_eq!(history_on(&f, &beta.id, user).await, Vec::new());
    assert_eq!(f.snapshots_of(alpha_id).await, 1, "still retained");

    // The next library validation sweeps, and recovers it.
    f.scanner.scan_all().await.unwrap();
    let recovered = history_on(&f, &beta.id, user).await;
    assert!(
        !recovered.is_empty() && recovered.iter().all(|(_, count)| *count == 3),
        "{recovered:?}"
    );
    assert_eq!(
        f.snapshots_of(alpha_id).await,
        0,
        "the snapshot is consumed"
    );
}

/// A watcher scan that does detach history still sweeps, so a destination an
/// earlier event saved (outside this scan's scope) gets it at once.
#[tokio::test]
async fn a_touched_scan_that_detached_history_recovers_it_onto_an_earlier_destination() {
    let f = Fixture::movies(&["A/Alpha.mkv", "B/Beta.mkv"]).await;
    f.scanner.scan_all().await.unwrap();
    let alpha = f.row("A/Alpha.mkv").await;
    let alpha_id = Uuid::parse_str(&alpha.id).unwrap();
    let beta = f.row("B/Beta.mkv").await;
    let beta_id = Uuid::parse_str(&beta.id).unwrap();
    for id in [alpha_id, beta_id] {
        f.store.save_provider_id(id, "Tmdb", "603").await.unwrap();
    }
    let user = seed_user(&f.db).await;
    play(&f.db, alpha_id, user, 3, 33, "2026-03-01").await;

    std::fs::remove_file(f.path("A/Alpha.mkv")).unwrap();
    f.scanner.scan_paths(&[f.path("A")]).await.unwrap();
    let recovered = history_on(&f, &beta.id, user).await;
    assert!(
        !recovered.is_empty() && recovered.iter().all(|(_, count)| *count == 3),
        "{recovered:?}"
    );
    assert_eq!(
        f.snapshots_of(alpha_id).await,
        0,
        "the snapshot is consumed"
    );
}

/// The first scan after a start always sweeps, whatever its passes: the
/// process does not know what was detached before it started.
#[tokio::test]
async fn the_first_touched_scan_after_a_restart_sweeps() {
    let f = Fixture::movies(&["A/Alpha.mkv", "B/Beta.mkv", "C/Gamma.mkv"]).await;
    f.scanner.scan_all().await.unwrap();
    let alpha = f.row("A/Alpha.mkv").await;
    let alpha_id = Uuid::parse_str(&alpha.id).unwrap();
    f.store
        .save_provider_id(alpha_id, "Tmdb", "603")
        .await
        .unwrap();
    let user = seed_user(&f.db).await;
    play(&f.db, alpha_id, user, 3, 33, "2026-03-01").await;
    std::fs::remove_file(f.path("A/Alpha.mkv")).unwrap();
    f.scanner.scan_paths(&[f.path("A")]).await.unwrap();
    let beta = f.row("B/Beta.mkv").await;
    let beta_id = Uuid::parse_str(&beta.id).unwrap();
    f.store
        .save_provider_id(beta_id, "Tmdb", "603")
        .await
        .unwrap();

    f.restarted_scanner()
        .scan_paths(&[f.path("C")])
        .await
        .unwrap();
    let recovered = history_on(&f, &beta.id, user).await;
    assert!(
        !recovered.is_empty() && recovered.iter().all(|(_, count)| *count == 3),
        "{recovered:?}"
    );
}

/// Two films are deleted when a running scan reports `percent`: Alpha with its file,
/// and Gamma, whose file stays. The scan waits there until both are gone, or goes on
/// beside the deletion. After one more scan, of Gamma's folder, Alpha's history is on
/// Beta, which has the same TMDB id, and Gamma's is on Gamma again. The first scan
/// runs its closing passes from 96 on. At 100 it has one step left: to give detached
/// history back.
#[rstest]
#[case::while_it_walks(1.0)]
#[case::while_it_closes(97.0)]
#[case::while_it_gives_back(100.0)]
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_beside_a_running_scan_loses_no_history(
    #[case] percent: f64,
    #[values(true, false)] the_scan_waits: bool,
) {
    let f = Fixture::movies(&["A/Alpha.mkv", "B/Beta.mkv", "C/Gamma.mkv"]).await;
    f.scanner.scan_all().await.unwrap();
    let [alpha, beta, gamma] = [
        f.row("A/Alpha.mkv").await.id,
        f.row("B/Beta.mkv").await.id,
        f.row("C/Gamma.mkv").await.id,
    ];
    let [alpha_id, beta_id, gamma_id] =
        [&alpha, &beta, &gamma].map(|id| Uuid::parse_str(id).unwrap());
    for id in [alpha_id, beta_id] {
        f.store.save_provider_id(id, "Tmdb", "603").await.unwrap();
    }
    let user = seed_user(&f.db).await;
    play(&f.db, alpha_id, user, 3, 33, "2026-03-01").await;
    play(&f.db, gamma_id, user, 5, 55, "2026-03-02").await;

    let deletion = Arc::new(Mutex::new(None));
    let report = {
        let (deletion, store) = (deletion.clone(), f.store.clone());
        let (file, runtime) = (f.path("A/Alpha.mkv"), tokio::runtime::Handle::current());
        move |at: f64| {
            let mut deletion = deletion.lock().unwrap();
            if at < percent || deletion.is_some() {
                return;
            }
            std::fs::remove_file(&file).unwrap();
            let store = store.clone();
            let delete = async move { store.delete_items(&[alpha_id, gamma_id]).await };
            let delete = runtime.spawn(delete);
            let end = Instant::now() + Duration::from_secs(30);
            tokio::task::block_in_place(|| {
                while the_scan_waits && !delete.is_finished() {
                    assert!(Instant::now() < end, "the deletion waits for the scan");
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            *deletion = Some(delete);
        }
    };
    let options = MetadataRefreshOptions::default();
    let cancel = ScanCancel::new();
    let run = ScanRun::new(&options, &options, &cancel).with_progress(&report);
    f.scanner.scan_target(&ScanTarget::All, run).await.unwrap();
    let deletion = deletion.lock().unwrap().take();
    let deleted = deletion.expect("the scan got there").await.unwrap();
    assert_eq!(deleted.unwrap().len(), 2);

    f.scanner.scan_paths(&[f.path("C")]).await.unwrap();
    for (id, count) in [(&beta, 3), (&gamma, 5)] {
        let history = history_on(&f, id, user).await;
        assert!(
            !history.is_empty() && history.iter().all(|(_, played)| *played == count),
            "{id}: {history:?}"
        );
    }
    assert_eq!(f.all_snapshots().await, 0, "every snapshot is consumed");
    let detached = history_on(&f, PLACEHOLDER_ITEM_ID, user).await;
    assert_eq!(detached, Vec::new(), "no history is left behind");
}
