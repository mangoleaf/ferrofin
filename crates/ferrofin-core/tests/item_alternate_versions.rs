//! A primary video's local alternate versions as the scan writes them
//! (`ItemPersistenceService::sync_local_versions`, the port of upstream's
//! `ItemPersistenceService.SaveItems` video branch,
//! `ItemPersistenceService.cs:651-780`), how they meet the version links a
//! merge writes, and the merge and split (`VideosController.MergeVersions`,
//! `DeleteAlternateSources`) around them.
//!
//! The first five tests transliterate upstream's
//! `ItemPersistenceAlternateVersionTests`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use ferrofin_core::event_manager::consumer_done;
use ferrofin_core::file_system::FerrofinFileSystem;
use ferrofin_core::item_type_lookup::{ItemTypeLookup, derive_item_id, stored_type_name};
use ferrofin_core::library_changed_notifier::LibraryChangedNotifier;
use ferrofin_core::{
    FerrofinEventManager, FerrofinItemCountService, FerrofinItemPersistenceService,
    FerrofinItemRepository, FerrofinLibraryManager, FerrofinLinkedChildrenService,
    FerrofinPeopleRepository, FerrofinVirtualFolderManager, LibraryScanner,
};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::rows::sorted_rows;
use ferrofin_db::test_support::{test_db, writes};
use ferrofin_drawing::{ImageCrateEncoder, ImageProcessor};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::EventManager;
use ferrofin_traits::library::{LibraryManager as _, VirtualFolderManager};
use ferrofin_traits::options::ItemImageInfo;
use ferrofin_traits::persistence::{
    ItemPersistenceService as _, ItemRepository, LocalVersionGroup,
};
use uuid::Uuid;

mod counting_images;
use counting_images::CountingImages;

const PRIMARY_PATH: &str = "/movies/Movie/Movie - 4K.mkv";
const VERSION_PATH: &str = "/movies/Movie/Movie - 1080p.mkv";

/// A stored movie at `path` (upstream's `CreateMovie`), owned by `owner`
/// when given — a local alternate is stored owned by its primary.
async fn movie(db: &Database, id: Uuid, path: &str, owner: Option<Uuid>, primary: Option<Uuid>) {
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Movie)
                .expect("movie type")
                .to_owned(),
            name: Some("Movie".to_owned()),
            path: Some(path.to_owned()),
            owner_id: owner.map(guid_to_db),
            primary_version_id: primary.map(guid_to_db),
            ..BaseItemEntity::default()
        }])
        .await
        .expect("save movie");
}

/// Sets `id`'s `Width`, which the merge's primary choice reads.
async fn set_width(db: &Database, id: Uuid, width: i64) {
    sql::query(r#"UPDATE "BaseItems" SET "Width" = ?2 WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .bind(width)
        .execute(db.writer())
        .await
        .expect("width");
}

/// Writes one `LinkedChildren` row as a database another writer left it.
async fn link(db: &Database, parent: Uuid, child: Uuid, child_type: i64, sort: i64) {
    sql::query(
        r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
           VALUES (?1, ?2, ?3, ?4)"#,
    )
    .bind(guid_to_db(parent))
    .bind(sort)
    .bind(guid_to_db(child))
    .bind(child_type)
    .execute(db.writer())
    .await
    .expect("link");
}

/// The scan's sync of one group whose versions it resolved.
async fn sync(db: &Database, primary: Uuid, versions: &[Uuid], released: &[Uuid]) {
    FerrofinItemPersistenceService::new(db.clone())
        .sync_local_versions(&[LocalVersionGroup {
            primary,
            versions: Some(versions.to_vec()),
            released: released.to_vec(),
        }])
        .await
        .expect("sync");
}

/// `(PrimaryVersionId, PresentationUniqueKey)` of `id`.
async fn version_of(db: &Database, id: Uuid) -> (Option<Uuid>, Option<String>) {
    let (primary, key): (Option<String>, Option<String>) = sql::query_as(
        r#"SELECT "PrimaryVersionId", "PresentationUniqueKey" FROM "BaseItems" WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(id))
    .fetch_one(db.pool())
    .await
    .expect("row");
    (primary.map(|p| Uuid::parse_str(&p).expect("guid")), key)
}

/// `OwnerId` of `id`.
async fn owner_of(db: &Database, id: Uuid) -> Option<Uuid> {
    let owner: Option<String> =
        sql::query_scalar(r#"SELECT "OwnerId" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("row");
    owner.map(|o| Uuid::parse_str(&o).expect("guid"))
}

/// The `LinkedChildren` rows under `parent`: `(ChildId, ChildType,
/// SortOrder)`.
async fn links_under(db: &Database, parent: Uuid) -> Vec<(Uuid, i32, i64)> {
    let rows: Vec<(String, i32, i64)> = sql::query_as(
        r#"SELECT "ChildId", "ChildType", "SortOrder" FROM "LinkedChildren"
           WHERE "ParentId" = ?1 ORDER BY "SortOrder""#,
    )
    .bind(guid_to_db(parent))
    .fetch_all(db.pool())
    .await
    .expect("links");
    rows.into_iter()
        .map(|(c, t, s)| (Uuid::parse_str(&c).expect("guid"), t, s))
        .collect()
}

async fn link_count(db: &Database) -> i64 {
    sql::query_scalar(r#"SELECT COUNT(*) FROM "LinkedChildren""#)
        .fetch_one(db.pool())
        .await
        .expect("count")
}

/// `id`'s "N" form, the presentation key of a video whose primary it is.
fn key(id: Uuid) -> String {
    id.as_simple().to_string()
}

fn library_manager(db: &Database) -> FerrofinLibraryManager {
    FerrofinLibraryManager::new(
        Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        )),
        Arc::new(FerrofinItemCountService::new(db.clone())),
        Arc::new(FerrofinItemPersistenceService::new(db.clone())),
        Arc::new(FerrofinPeopleRepository::new(db.clone())),
    )
}

/// `SaveItems_LocalAlternateVersionAlreadyAnItem_SetsPrimaryVersionId`.
#[tokio::test]
async fn local_alternate_version_already_an_item_sets_primary_version_id() {
    let db = test_db().await;
    let primary = Uuid::parse_str("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa").expect("guid");
    let version = Uuid::parse_str("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb").expect("guid");

    // The version was scanned as a standalone movie before it became a
    // version, so it has a presentation key of its own and no primary.
    movie(&db, version, VERSION_PATH, None, None).await;
    sql::query(r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = 'standalone' WHERE "Id" = ?1"#)
        .bind(guid_to_db(version))
        .execute(db.writer())
        .await
        .expect("key");
    assert_eq!(version_of(&db, version).await.0, None);

    // Now the scan folds it into a primary.
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    sync(&db, primary, &[version], &[]).await;

    assert_eq!(links_under(&db, primary).await, vec![(version, 2, 0)]);
    assert_eq!(link_count(&db).await, 1);
    // Presentation-key grouping has to collapse it onto the primary as well.
    assert_eq!(
        version_of(&db, version).await,
        (Some(primary), Some(key(primary)))
    );
}

/// `SaveItems_LinkedAlternateVersionAlreadyAnItem_SetsPrimaryVersionId`. A
/// linked version is a merge's here
/// (`ItemPersistenceService::set_primary_version_id`), not a list on the
/// saved primary; it is written linked (3) though the files share a folder.
#[tokio::test]
async fn linked_alternate_version_already_an_item_sets_primary_version_id() {
    let db = test_db().await;
    let svc = FerrofinItemPersistenceService::new(db.clone());
    let primary = Uuid::parse_str("cccccccc-cccc-cccc-cccc-cccccccccccc").expect("guid");
    let version = Uuid::parse_str("dddddddd-dddd-dddd-dddd-dddddddddddd").expect("guid");
    movie(&db, version, VERSION_PATH, None, None).await;
    movie(&db, primary, PRIMARY_PATH, None, None).await;

    svc.set_primary_version_id(version, Some(primary))
        .await
        .expect("merge");

    assert_eq!(links_under(&db, primary).await, vec![(version, 3, 0)]);
    assert_eq!(link_count(&db).await, 1);
    assert_eq!(version_of(&db, version).await.0, Some(primary));
}

/// `SaveItems_VersionAlreadyPointingAtPrimary_LeavesItAlone`.
#[tokio::test]
async fn version_already_pointing_at_primary_leaves_it_alone() {
    let db = test_db().await;
    let primary = Uuid::parse_str("eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee").expect("guid");
    let version = Uuid::parse_str("ffffffff-ffff-ffff-ffff-ffffffffffff").expect("guid");
    movie(&db, version, VERSION_PATH, None, Some(primary)).await;
    movie(&db, primary, PRIMARY_PATH, None, None).await;

    sync(&db, primary, &[version], &[]).await;

    assert_eq!(
        version_of(&db, version).await,
        (Some(primary), Some(key(primary)))
    );
}

/// `SaveItems_VideoListedAmongItsOwnVersions_KeepsItsOwnPrimaryVersionId`.
#[tokio::test]
async fn video_listed_among_its_own_versions_keeps_its_own_primary_version_id() {
    let db = test_db().await;
    let primary = Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("guid");
    movie(&db, primary, PRIMARY_PATH, None, None).await;

    sync(&db, primary, &[primary], &[]).await;

    assert_eq!(version_of(&db, primary).await.0, None);
}

/// `SaveItems_PromotedVersionStillPointingAtOldPrimary_DoesNotCreateACycle`:
/// no pointer cycle. Upstream gets there by skipping the old primary's
/// demotion (`:731`) and leaving the promoted video pointing at it — which
/// hides the whole group (the promoted video is a version, the old primary
/// owned by it once the scan owns it). Ferrofin releases the promoted video
/// instead, local beating linked, and demotes the old primary to it: the
/// group's primary is visible and the expected values differ from the C#
/// test's on purpose.
#[tokio::test]
async fn promoted_version_still_pointing_at_old_primary_does_not_create_a_cycle() {
    let db = test_db().await;
    let promoted = Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("guid");
    let old_primary = Uuid::parse_str("33333333-3333-3333-3333-333333333333").expect("guid");
    movie(&db, old_primary, VERSION_PATH, None, None).await;

    // The rescan resolves this one as the primary of the group, but it still
    // carries the pointer to the version it was promoted over.
    movie(&db, promoted, PRIMARY_PATH, None, Some(old_primary)).await;
    sync(&db, promoted, &[old_primary], &[]).await;

    // Pointing the old primary back while the promoted video keeps its
    // pointer would make a cycle; the promoted video lets go instead.
    assert_eq!(version_of(&db, promoted).await, (None, Some(key(promoted))));
    assert_eq!(
        version_of(&db, old_primary).await,
        (Some(promoted), Some(key(promoted)))
    );
}

/// Local outranks linked within the primary's own list (`:688-692`): the
/// pair's merge row becomes the local one. A merge under another primary is
/// that primary's: the save never touches another parent's rows.
#[tokio::test]
async fn a_local_version_takes_the_pairs_merge_row_and_leaves_other_parents_alone() {
    let db = test_db().await;
    let svc = FerrofinItemPersistenceService::new(db.clone());
    let (primary, version, other, other_version) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, version, VERSION_PATH, None, None).await;
    movie(&db, other, "/movies/Other/Other.mkv", None, None).await;
    movie(
        &db,
        other_version,
        "/movies/Elsewhere/Movie.mkv",
        None,
        None,
    )
    .await;
    svc.set_primary_version_id(other_version, Some(primary))
        .await
        .expect("merge");
    svc.set_primary_version_id(version, Some(other))
        .await
        .expect("merge");

    sync(&db, primary, &[other_version, version], &[]).await;

    assert_eq!(
        links_under(&db, primary).await,
        vec![(other_version, 2, 0), (version, 2, 1)]
    );
    assert_eq!(links_under(&db, other).await, vec![(version, 3, 0)]);
    assert_eq!(version_of(&db, version).await.0, Some(primary));
}

/// Upstream drops the row of an owned version the primary no longer lists
/// and deletes that item (`:758-781`); here the row is unlinked and left for
/// the scan's prune (owner decision D9b), still hidden by its owner.
#[tokio::test]
async fn an_owned_version_no_longer_listed_loses_its_link() {
    let db = test_db().await;
    let (primary, kept, dropped) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, kept, VERSION_PATH, Some(primary), None).await;
    movie(
        &db,
        dropped,
        "/movies/Movie/Movie - 720p.mkv",
        Some(primary),
        None,
    )
    .await;
    sync(&db, primary, &[dropped, kept], &[]).await;

    sync(&db, primary, &[kept], &[]).await;

    assert_eq!(links_under(&db, primary).await, vec![(kept, 2, 0)]);
    assert_eq!(version_of(&db, dropped).await.0, Some(primary));
    assert_eq!(owner_of(&db, dropped).await, Some(primary));
}

/// A version the scan took out of the group (owned by the primary before
/// the save, by none after) stops pointing at it.
#[tokio::test]
async fn a_released_version_points_at_nothing_again() {
    let db = test_db().await;
    let (primary, version) = (Uuid::new_v4(), Uuid::new_v4());
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, version, VERSION_PATH, Some(primary), None).await;
    sync(&db, primary, &[version], &[]).await;
    // The save that released it: no longer owned.
    movie(&db, version, VERSION_PATH, None, Some(primary)).await;

    sync(&db, primary, &[], &[version]).await;

    assert_eq!(link_count(&db).await, 0);
    assert_eq!(version_of(&db, version).await, (None, Some(key(version))));
}

/// A scan that stopped before it resolved the group knows only what it
/// released: the released version's link goes, the group's other owned
/// version keeps its own.
#[tokio::test]
async fn an_unknown_group_loses_only_its_released_version() {
    let db = test_db().await;
    let (primary, kept, released) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, kept, VERSION_PATH, Some(primary), None).await;
    movie(
        &db,
        released,
        "/movies/Movie/Movie - 720p.mkv",
        Some(primary),
        None,
    )
    .await;
    sync(&db, primary, &[kept, released], &[]).await;
    movie(
        &db,
        released,
        "/movies/Movie/Movie - 720p.mkv",
        None,
        Some(primary),
    )
    .await;

    FerrofinItemPersistenceService::new(db.clone())
        .sync_local_versions(&[LocalVersionGroup {
            primary,
            versions: None,
            released: vec![released],
        }])
        .await
        .expect("sync");

    assert_eq!(links_under(&db, primary).await, vec![(kept, 2, 0)]);
    assert_eq!(
        version_of(&db, kept).await,
        (Some(primary), Some(key(primary)))
    );
    assert_eq!(version_of(&db, released).await.0, None);
}

/// What a merge wrote is not the scan's: a merge's row stays behind the
/// local versions, pointer and all — and so does a type-2 row whose child
/// nothing owns (a same-folder merge as Ferrofin once typed it, before
/// `retype_merged_version_links`). A second sync changes nothing.
#[tokio::test]
async fn a_merge_versions_row_survives_a_sync() {
    let db = test_db().await;
    let svc = FerrofinItemPersistenceService::new(db.clone());
    let (primary, local, merged, legacy) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(
        &db,
        merged,
        "/movies/Movie/Movie (Director's Cut).mkv",
        None,
        None,
    )
    .await;
    movie(
        &db,
        legacy,
        "/movies/Movie/Movie (Remastered).mkv",
        None,
        Some(primary),
    )
    .await;
    movie(&db, local, VERSION_PATH, Some(primary), None).await;
    svc.set_primary_version_id(merged, Some(primary))
        .await
        .expect("merge");
    link(&db, primary, legacy, 2, 1).await;

    for _ in 0..2 {
        sync(&db, primary, &[local], &[]).await;
        assert_eq!(
            links_under(&db, primary).await,
            vec![(local, 2, 0), (merged, 3, 1), (legacy, 2, 2)]
        );
    }
    for version in [merged, legacy] {
        assert_eq!(
            version_of(&db, version).await,
            (Some(primary), Some(key(primary)))
        );
    }
}

/// A version not stored is skipped (upstream logs and skips it), and a
/// primary not stored writes nothing; several groups sync in one call.
#[tokio::test]
async fn a_version_or_primary_not_stored_is_skipped() {
    let db = test_db().await;
    let (primary, version, ghost) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, version, VERSION_PATH, Some(primary), None).await;

    FerrofinItemPersistenceService::new(db.clone())
        .sync_local_versions(&[
            LocalVersionGroup {
                primary,
                versions: Some(vec![ghost, version]),
                released: Vec::new(),
            },
            LocalVersionGroup {
                primary: ghost,
                versions: Some(vec![version]),
                released: Vec::new(),
            },
        ])
        .await
        .expect("sync");

    assert_eq!(links_under(&db, primary).await, vec![(version, 2, 0)]);
    assert_eq!(link_count(&db).await, 1);
}

/// `DELETE /Videos/{id}/AlternateSources` splits the merge only
/// (`VideosController.DeleteAlternateSources` unlinks
/// `GetLinkedAlternateVersions`): the primary's local versions stay — an
/// owned one, and an unowned one under a local row (a 10.11 adoption's).
#[tokio::test]
async fn split_keeps_the_local_versions() {
    let db = test_db().await;
    let library = library_manager(&db);
    let persistence = FerrofinItemPersistenceService::new(db.clone());
    let (primary, local, adopted, merged) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, local, VERSION_PATH, Some(primary), None).await;
    movie(
        &db,
        adopted,
        "/movies/Movie/Movie - 720p.mkv",
        None,
        Some(primary),
    )
    .await;
    movie(&db, merged, "/movies/Elsewhere/Movie.mkv", None, None).await;
    sync(&db, primary, &[local], &[]).await;
    link(&db, primary, adopted, 2, 1).await;
    persistence
        .set_primary_version_id(merged, Some(primary))
        .await
        .expect("merge");

    // Asked of a local version, the split reaches its primary's group.
    library
        .remove_alternate_sources(local)
        .await
        .expect("split");

    assert_eq!(version_of(&db, merged).await, (None, Some(key(merged))));
    for version in [local, adopted] {
        assert_eq!(
            version_of(&db, version).await,
            (Some(primary), Some(key(primary)))
        );
    }
    assert_eq!(
        links_under(&db, primary).await,
        vec![(local, 2, 0), (adopted, 2, 1)]
    );
}

/// A library manager with the provider manager and image processor the server
/// gives it, each save announced to a `LibraryChangedNotifier` that the test
/// flushes.
struct Announcing {
    library: FerrofinLibraryManager,
    persistence: Arc<FerrofinItemPersistenceService>,
    notifier: Arc<LibraryChangedNotifier>,
    changes: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    images: Arc<CountingImages>,
    _metadata: tempfile::TempDir,
}

impl Announcing {
    fn new(db: &Database) -> Self {
        let metadata = tempfile::tempdir().expect("tmp");
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let events = FerrofinEventManager::new();
        let changes = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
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
        // Its window never closes on its own: the test flushes it.
        let notifier = Arc::new(LibraryChangedNotifier::new(
            Arc::new(events) as Arc<dyn EventManager>,
            std::time::Duration::from_secs(3600),
        ));
        persistence.set_change_notifier(Arc::clone(&notifier));
        let images = Arc::new(CountingImages::new(ImageProcessor::new(
            Arc::new(ImageCrateEncoder::new()),
            metadata.path().join("cache"),
        )));
        let library = FerrofinLibraryManager::new(
            Arc::new(FerrofinItemRepository::new(
                db.clone(),
                Arc::new(ItemTypeLookup::new()),
            )),
            Arc::new(FerrofinItemCountService::new(db.clone())),
            persistence.clone(),
            Arc::new(FerrofinPeopleRepository::new(db.clone())),
        )
        .with_providers(Arc::new(
            ferrofin_providers::LocalProviderManager::default()
                .with_image_store(persistence.clone(), metadata.path().join("metadata"))
                .with_image_processor(images.clone()),
        ));
        Self {
            library,
            persistence,
            notifier,
            changes,
            images,
            _metadata: metadata,
        }
    }

    /// The ids announced as updated since the last call.
    async fn updated(&self) -> Vec<String> {
        self.notifier.flush().await;
        std::mem::take(&mut *self.changes.lock().expect("changes"))
            .iter()
            .flat_map(|c| c["ItemsUpdated"].as_array().cloned().unwrap_or_default())
            .map(|v| v.as_str().unwrap_or_default().to_owned())
            .collect()
    }
}

/// Sets every row's `DateLastSaved` back, so a save shows.
async fn age_saves(db: &Database) {
    sql::query(r#"UPDATE "BaseItems" SET "DateLastSaved" = '2000-01-01 00:00:00'"#)
        .execute(db.writer())
        .await
        .expect("age");
}

/// Whether `id` was saved since [`age_saves`].
async fn saved(db: &Database, id: Uuid) -> bool {
    let saved: String =
        sql::query_scalar(r#"SELECT "DateLastSaved" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("row");
    saved != "2000-01-01 00:00:00"
}

/// Logs each later save of a `DateLastSaved`, for [`saves`].
async fn log_saves(db: &Database) {
    let saves = r#"UPDATE OF "DateLastSaved" ON "BaseItems""#;
    writes::record_writes(db, saves, "TRUE", r#"NEW."Id""#).await;
}

/// The videos saved since the last call, in order, one entry per save.
async fn saves(db: &Database) -> Vec<Uuid> {
    let saves = writes::take_writes(db).await;
    saves
        .into_iter()
        .map(|(_, id)| Uuid::parse_str(&id.expect("an id")).expect("guid"))
        .collect()
}

/// Makes every write of `column` in `id`'s row fail, any row's without an
/// `id`, until [`writes::allow_writes`].
async fn refuse_writes(db: &Database, column: &str, id: Option<Uuid>) {
    let when = id.map_or_else(
        || "TRUE".to_owned(),
        |id| format!(r#"OLD."Id" = '{}'"#, guid_to_db(id)),
    );
    let event = format!(r#"UPDATE OF "{column}" ON "BaseItems""#);
    writes::refuse_writes(db, &event, &when).await;
}

/// `DeleteAlternateSources` saves each version, then the primary
/// (`VideosController.cs:160-171`): each save stamps `DateLastSaved` and is
/// announced, so open clients are told the versions split (`ItemsUpdated`).
#[tokio::test]
async fn split_saves_and_announces_each_version_and_the_primary() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let (primary, merged) = (Uuid::new_v4(), Uuid::new_v4());
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, merged, "/movies/Elsewhere/Movie.mkv", None, None).await;

    // Asked of the version, which stands for its primary, or of the primary.
    for asked in [merged, primary] {
        announcing
            .persistence
            .set_primary_version_id(merged, Some(primary))
            .await
            .expect("merge");
        age_saves(&db).await;

        announcing
            .library
            .remove_alternate_sources(asked)
            .await
            .expect("split");

        assert_eq!(version_of(&db, merged).await, (None, Some(key(merged))));
        let updated = announcing.updated().await;
        for id in [merged, primary] {
            assert!(saved(&db, id).await, "{asked}: {id} was not saved");
            assert!(
                updated.contains(&key(id)),
                "{asked}: {id} not in {updated:?}"
            );
        }
    }
}

/// `MergeVersions` saves each video it links, then the primary
/// (`VideosController.cs:224, 249, 254`): each save stamps `DateLastSaved`
/// and is announced, so open clients are told the videos merged
/// (`ItemsUpdated`). A merge that finds every video linked already saves them
/// all again.
#[tokio::test]
async fn merge_saves_and_announces_each_video_and_the_primary() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let (primary, merged) = (Uuid::new_v4(), Uuid::new_v4());
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, merged, "/movies/Elsewhere/Movie.mkv", None, None).await;
    set_width(&db, primary, 3840).await;
    set_width(&db, merged, 1920).await;

    // Unlinked, then already linked.
    for round in ["unlinked", "linked"] {
        age_saves(&db).await;

        announcing
            .library
            .merge_versions(&[merged, primary])
            .await
            .expect("merge");

        assert_eq!(
            version_of(&db, merged).await,
            (Some(primary), Some(key(primary)))
        );
        let updated = announcing.updated().await;
        for id in [merged, primary] {
            assert!(saved(&db, id).await, "{round}: {id} was not saved");
            assert!(
                updated.contains(&key(id)),
                "{round}: {id} not in {updated:?}"
            );
        }
    }
}

/// A video named twice passes the two-video check (`.OfType<Video>()` keeps
/// both entries), is its own primary and links nothing: upstream saves it
/// alone (`VideosController.cs:253-254`). A version stays in its group.
#[tokio::test]
async fn merging_one_video_named_twice_only_saves_it() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let (primary, version) = (Uuid::new_v4(), Uuid::new_v4());
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, version, "/movies/Elsewhere/Movie.mkv", None, None).await;
    announcing
        .persistence
        .set_primary_version_id(version, Some(primary))
        .await
        .expect("link");
    let before = links_under(&db, primary).await;
    announcing.updated().await;
    age_saves(&db).await;

    announcing
        .library
        .merge_versions(&[version, version])
        .await
        .expect("merge");

    assert_eq!(
        version_of(&db, version).await,
        (Some(primary), Some(key(primary)))
    );
    assert_eq!(links_under(&db, primary).await, before);
    assert!(saved(&db, version).await);
    assert!(!saved(&db, primary).await);
    assert!(announcing.updated().await.contains(&key(version)));
}

/// Merging M, which has a version V, into P, which has a version O: M, V and
/// P changed, so each is saved and announced once, P after its versions are
/// in place. Nothing about O changed.
#[tokio::test]
async fn a_merge_saves_each_changed_video_once_and_the_primary_last() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let (p, o, m, v) = (
        Uuid::from_u128(0x91),
        Uuid::from_u128(0x92),
        Uuid::from_u128(0x93),
        Uuid::from_u128(0x94),
    );
    for id in [p, o, m, v] {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
    }
    for (version, of) in [(o, p), (v, m)] {
        announcing
            .persistence
            .set_primary_version_id(version, Some(of))
            .await
            .expect("earlier merge");
    }
    announcing.updated().await;
    log_saves(&db).await;

    announcing
        .library
        .merge_versions(&[m, p])
        .await
        .expect("merge");

    for version in [o, m, v] {
        assert_eq!(version_of(&db, version).await, (Some(p), Some(key(p))));
    }
    assert_eq!(saves(&db).await, vec![m, v, p]);
    let mut updated = announcing.updated().await;
    updated.sort();
    assert_eq!(updated, vec![key(p), key(m), key(v)]);
}

/// A video that joins a merged pair is saved with the primary; the version
/// linked before is as it was.
#[tokio::test]
async fn a_merge_leaves_a_version_linked_before_unsaved() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let (primary, linked, joining) = (
        Uuid::from_u128(0xa1),
        Uuid::from_u128(0xa2),
        Uuid::from_u128(0xa3),
    );
    for id in [primary, linked, joining] {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
    }
    announcing
        .persistence
        .set_primary_version_id(linked, Some(primary))
        .await
        .expect("earlier merge");
    log_saves(&db).await;

    announcing
        .library
        .merge_versions(&[joining, linked, primary])
        .await
        .expect("merge");

    assert_eq!(version_of(&db, joining).await.0, Some(primary));
    assert_eq!(saves(&db).await, vec![joining, primary]);
}

/// The links come first, so a merge whose saves fail has linked every video;
/// asked for again, it finds nothing to link and saves them all.
#[tokio::test]
async fn a_merge_whose_saves_failed_saves_every_video_when_asked_again() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let (primary, a, b) = (
        Uuid::from_u128(0xb1),
        Uuid::from_u128(0xb2),
        Uuid::from_u128(0xb3),
    );
    for id in [primary, a, b] {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
    }
    set_width(&db, primary, 3840).await;
    announcing.updated().await;
    log_saves(&db).await;
    refuse_writes(&db, "DateLastSaved", None).await;

    let merged = announcing.library.merge_versions(&[a, b, primary]).await;

    assert!(merged.is_err(), "{merged:?}");
    for version in [a, b] {
        assert_eq!(version_of(&db, version).await.0, Some(primary));
    }
    assert_eq!(saves(&db).await, Vec::<Uuid>::new());
    assert_eq!(announcing.updated().await, Vec::<String>::new());

    writes::allow_writes(&db).await;
    announcing
        .library
        .merge_versions(&[a, b, primary])
        .await
        .expect("merge again");

    assert_eq!(saves(&db).await, vec![a, b, primary]);
    let mut updated = announcing.updated().await;
    updated.sort();
    assert_eq!(updated, vec![key(primary), key(a), key(b)]);
}

/// A version that moved to the primary is not named by the merge, and is
/// saved all the same when the merge is asked for again.
#[tokio::test]
async fn a_moved_version_whose_save_failed_is_saved_when_asked_again() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let [p, o, m, v] = [0xb4, 0xb5, 0xb6, 0xb7].map(Uuid::from_u128);
    for id in [p, o, m, v] {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
    }
    for (version, of) in [(o, p), (v, m)] {
        announcing
            .persistence
            .set_primary_version_id(version, Some(of))
            .await
            .expect("earlier merge");
    }
    log_saves(&db).await;
    refuse_writes(&db, "DateLastSaved", None).await;

    let merged = announcing.library.merge_versions(&[m, p]).await;

    assert!(merged.is_err(), "{merged:?}");
    assert_eq!(version_of(&db, v).await.0, Some(p));

    writes::allow_writes(&db).await;
    announcing
        .library
        .merge_versions(&[m, p])
        .await
        .expect("merge again");

    let mut saved = saves(&db).await;
    assert_eq!(saved.pop(), Some(p));
    assert!(saved.contains(&m) && saved.contains(&v), "{saved:?}");
}

/// A merge that fails on one video saves what it linked before it, which a
/// later merge finds linked already and does not save.
#[tokio::test]
async fn a_merge_that_fails_part_way_saves_what_it_linked() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let (primary, linked, refused) = (
        Uuid::from_u128(0xc1),
        Uuid::from_u128(0xc2),
        Uuid::from_u128(0xc3),
    );
    for id in [primary, linked, refused] {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
    }
    set_width(&db, primary, 3840).await;
    log_saves(&db).await;
    refuse_writes(&db, "PrimaryVersionId", Some(refused)).await;
    let ids = [linked, refused, primary];

    let merged = announcing.library.merge_versions(&ids).await;

    assert!(merged.is_err(), "{merged:?}");
    assert_eq!(version_of(&db, linked).await.0, Some(primary));
    assert_eq!(version_of(&db, refused).await.0, None);
    assert_eq!(saves(&db).await, vec![linked, primary]);

    writes::allow_writes(&db).await;
    announcing
        .library
        .merge_versions(&ids)
        .await
        .expect("merge");

    assert_eq!(version_of(&db, refused).await.0, Some(primary));
    assert_eq!(saves(&db).await, vec![refused, primary]);
}

/// A split unlinks every version before it saves any, each once and the
/// primary last. A video with nothing to split is saved, as upstream does.
#[tokio::test]
async fn a_split_unlinks_every_version_before_it_saves() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let (primary, a, b) = (
        Uuid::from_u128(0xd1),
        Uuid::from_u128(0xd2),
        Uuid::from_u128(0xd3),
    );
    for id in [primary, a, b] {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
    }
    log_saves(&db).await;
    for refused in [true, false] {
        for version in [a, b] {
            announcing
                .persistence
                .set_primary_version_id(version, Some(primary))
                .await
                .expect("merge");
        }
        if refused {
            refuse_writes(&db, "DateLastSaved", None).await;
        }

        let split = announcing.library.remove_alternate_sources(primary).await;

        assert_eq!(split.is_err(), refused, "{split:?}");
        for version in [a, b] {
            assert_eq!(version_of(&db, version).await.0, None, "{refused}");
        }
        if refused {
            writes::allow_writes(&db).await;
        }
    }
    let mut saved = saves(&db).await;
    assert_eq!(saved.pop(), Some(primary));
    saved.sort();
    assert_eq!(saved, vec![a, b]);

    announcing
        .library
        .remove_alternate_sources(a)
        .await
        .expect("nothing to split");

    assert_eq!(saves(&db).await, vec![a]);
}

/// Two requests at once leave what they leave one after the other: no version
/// of a version when two merges share a video, and no group half split when a
/// merge meets a split.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merges_and_splits_at_once_leave_no_half_made_group() {
    let dir = tempfile::tempdir().expect("tmp");
    let db = ferrofin_db::test_support::file_db(&dir.path().join("race.db")).await;
    let library = Arc::new(Announcing::new(&db).library);
    let ids @ [a, b, c] = [0xf1, 0xf2, 0xf3].map(Uuid::from_u128);
    for id in ids {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
    }
    set_width(&db, a, 3840).await;
    let merge = |ids: Vec<Uuid>| {
        let library = Arc::clone(&library);
        tokio::spawn(async move { library.merge_versions(&ids).await })
    };
    for round in 0..40 {
        for id in ids {
            library.remove_alternate_sources(id).await.expect("split");
        }

        let (left, right) = tokio::join!(merge(vec![a, b]), merge(vec![b, c]));

        left.expect("task").expect("merge");
        right.expect("task").expect("merge");
        for id in ids {
            if let (Some(of), _) = version_of(&db, id).await {
                assert_eq!(version_of(&db, of).await.0, None, "round {round}: {id}");
            }
        }

        library.merge_versions(&ids).await.expect("merge");
        let split = {
            let library = Arc::clone(&library);
            tokio::spawn(async move { library.remove_alternate_sources(a).await })
        };

        let (merged, split) = tokio::join!(merge(ids.to_vec()), split);

        merged.expect("task").expect("merge");
        split.expect("task").expect("split");
        assert_eq!(
            version_of(&db, b).await.0,
            version_of(&db, c).await.0,
            "round {round}"
        );
    }
}

/// Neither a merge nor a split changes an image, so neither opens one.
#[tokio::test]
async fn neither_a_merge_nor_a_split_measures_an_image() {
    let db = test_db().await;
    let announcing = Announcing::new(&db);
    let art = tempfile::tempdir().expect("tmp");
    let (primary, merged) = (Uuid::from_u128(0xe1), Uuid::from_u128(0xe2));
    for id in [primary, merged] {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
        let poster = art.path().join(format!("{id}.png"));
        image::RgbImage::new(8, 12).save(&poster).expect("poster");
        announcing
            .persistence
            .save_item_images(
                id,
                &[ItemImageInfo {
                    path: poster.to_string_lossy().into_owned(),
                    image_type: ImageType::Primary,
                    date_modified: chrono::Utc::now(),
                    ..ItemImageInfo::default()
                }],
            )
            .await
            .expect("image row");
    }

    announcing
        .library
        .merge_versions(&[primary, merged])
        .await
        .expect("merge");
    announcing
        .library
        .remove_alternate_sources(primary)
        .await
        .expect("split");

    assert_eq!(announcing.images.measured(), 0);
}

/// `GetItemById<Video>(item.PrimaryVersionId.Value)` is null for a version
/// whose primary is gone or is no video, and the controller answers `404`
/// before it changes anything (`VideosController.cs:150-158`).
#[tokio::test]
async fn split_of_a_version_whose_primary_is_no_video_is_not_found() {
    let db = test_db().await;
    let library = library_manager(&db);
    let folder = Uuid::new_v4();
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[BaseItemEntity {
            id: guid_to_db(folder),
            type_: stored_type_name(BaseItemKind::Folder)
                .expect("folder type")
                .to_owned(),
            name: Some("Folder".to_owned()),
            path: Some("/movies/Folder".to_owned()),
            is_folder: true,
            ..BaseItemEntity::default()
        }])
        .await
        .expect("save folder");
    for primary in [Uuid::new_v4(), folder] {
        let version = Uuid::new_v4();
        movie(&db, version, VERSION_PATH, None, Some(primary)).await;

        let split = library.remove_alternate_sources(version).await;

        assert!(
            matches!(split, Err(ServiceError::NotFound(_))),
            "{primary}: {split:?}"
        );
        assert_eq!(version_of(&db, version).await.0, Some(primary));
    }
}

/// `POST /Videos/MergeVersions` picks the first video (by id) that already
/// has versions and is no version itself, however narrow; with none, the
/// widest.
#[tokio::test]
async fn merge_versions_keeps_a_video_with_versions_as_the_primary() {
    let db = test_db().await;
    let library = library_manager(&db);
    let primary = Uuid::from_u128(0x30);
    let local = Uuid::from_u128(0x31);
    let wide = Uuid::from_u128(0x10);
    movie(&db, primary, PRIMARY_PATH, None, None).await;
    movie(&db, local, VERSION_PATH, Some(primary), None).await;
    movie(&db, wide, "/movies/Elsewhere/Movie.mkv", None, None).await;
    set_width(&db, primary, 640).await;
    set_width(&db, wide, 3840).await;
    sync(&db, primary, &[local], &[]).await;

    library
        .merge_versions(&[wide, primary])
        .await
        .expect("merge");

    assert_eq!(version_of(&db, primary).await.0, None);
    assert_eq!(version_of(&db, wide).await.0, Some(primary));

    // Two videos without versions: the widest, the first of equals.
    let (a, b, c) = (
        Uuid::from_u128(0x41),
        Uuid::from_u128(0x42),
        Uuid::from_u128(0x43),
    );
    for (id, width) in [(a, 1280), (b, 1920), (c, 1920)] {
        movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
        set_width(&db, id, width).await;
    }
    library.merge_versions(&[c, a, b]).await.expect("merge");
    assert_eq!(version_of(&db, b).await.0, None);
    for id in [a, c] {
        assert_eq!(version_of(&db, id).await.0, Some(b));
    }
}

/// A library manager over two movie libraries, at `tmp/a` and `tmp/b`.
async fn two_libraries(db: &Database, tmp: &Path) -> FerrofinLibraryManager {
    let vf: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(tmp.join("default"))
            .with_item_store(Arc::new(FerrofinItemPersistenceService::new(db.clone()))),
    );
    for name in ["a", "b"] {
        let location = tmp.join(name);
        std::fs::create_dir_all(&location).expect("mkdir");
        vf.add_virtual_folder(
            name,
            Some(CollectionTypeOptions::movies),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: location.to_string_lossy().into_owned(),
                }],
                ..LibraryOptions::default()
            },
        )
        .await
        .expect("add library");
    }
    library_manager(db).with_virtual_folders(vf)
}

/// Merging Alpha (1920 wide) and Beta (1280), then Beta and Gamma (640):
/// Beta, the widest of the second merge, is a version of Alpha, so Alpha
/// heads that merge too. One group of all three, Alpha saved last as its
/// primary. Upstream makes Beta the primary and hangs Gamma under it, out of
/// every listing and every version picker (owner decision 2026-12-25).
#[tokio::test]
async fn a_merge_whose_widest_video_is_a_version_joins_its_heads_group() {
    let tmp = tempfile::tempdir().expect("tmp");
    let db = test_db().await;
    let library = two_libraries(&db, tmp.path()).await;
    let (alpha, beta, gamma) = (
        Uuid::from_u128(0xc1),
        Uuid::from_u128(0xc2),
        Uuid::from_u128(0xc3),
    );
    for (id, width) in [(alpha, 1920), (beta, 1280), (gamma, 640)] {
        let path = tmp.path().join(format!("a/{id}/Movie.mkv"));
        movie(&db, id, &path.to_string_lossy(), None, None).await;
        set_width(&db, id, width).await;
    }
    library
        .merge_versions(&[alpha, beta])
        .await
        .expect("first merge");
    log_saves(&db).await;

    library
        .merge_versions(&[beta, gamma])
        .await
        .expect("second merge");

    assert_eq!(version_of(&db, alpha).await.0, None);
    for version in [beta, gamma] {
        assert_eq!(
            version_of(&db, version).await,
            (Some(alpha), Some(key(alpha))),
            "{version}"
        );
    }
    assert_eq!(
        links_under(&db, alpha).await,
        vec![(beta, 3, 0), (gamma, 3, 1)]
    );
    let found = links_under(&db, beta).await;
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(saves(&db).await, vec![gamma, alpha]);
}

/// With no library configured, the `TopParentId` decides whether Beta's head
/// is in its library; a head that is a version itself never heads the merge.
/// Each case merges Beta, a version of Alpha, with the narrower Gamma.
#[tokio::test]
async fn without_libraries_the_top_parent_decides_and_a_chained_head_never_heads() {
    for case in ["same top parent", "other top parent", "chained head"] {
        let db = test_db().await;
        let library = library_manager(&db);
        let persistence = FerrofinItemPersistenceService::new(db.clone());
        let (alpha, beta, gamma, zeta) = (
            Uuid::from_u128(0xe1),
            Uuid::from_u128(0xe2),
            Uuid::from_u128(0xe3),
            Uuid::from_u128(0xe4),
        );
        for (id, width) in [(alpha, 1920), (beta, 1280), (gamma, 640), (zeta, 3840)] {
            movie(&db, id, &format!("/movies/{id}/Movie.mkv"), None, None).await;
            set_width(&db, id, width).await;
        }
        persistence
            .set_primary_version_id(beta, Some(alpha))
            .await
            .expect("earlier merge");
        match case {
            "other top parent" => {
                sql::query(r#"UPDATE "BaseItems" SET "TopParentId" = 'elsewhere' WHERE "Id" = ?1"#)
                    .bind(guid_to_db(alpha))
                    .execute(db.writer())
                    .await
                    .expect("top parent");
            }
            "chained head" => persistence
                .set_primary_version_id(alpha, Some(zeta))
                .await
                .expect("chain"),
            _ => {}
        }

        library.merge_versions(&[beta, gamma]).await.expect("merge");

        let (head, beta_points_at) = if case == "same top parent" {
            (alpha, Some(alpha))
        } else {
            (beta, None)
        };
        assert_eq!(version_of(&db, beta).await.0, beta_points_at, "{case}");
        assert_eq!(version_of(&db, gamma).await.0, Some(head), "{case}");
    }
}

/// The same merges with Alpha in another library: Beta leaves Alpha's group
/// and heads Gamma, so no group gains a video from another library.
#[tokio::test]
async fn a_version_whose_head_is_in_another_library_heads_the_merge() {
    let tmp = tempfile::tempdir().expect("tmp");
    let db = test_db().await;
    let library = two_libraries(&db, tmp.path()).await;
    let (alpha, beta, gamma) = (
        Uuid::from_u128(0xd1),
        Uuid::from_u128(0xd2),
        Uuid::from_u128(0xd3),
    );
    for (id, library, width) in [(alpha, "b", 1920), (beta, "a", 1280), (gamma, "a", 640)] {
        let path = tmp.path().join(format!("{library}/{id}/Movie.mkv"));
        movie(&db, id, &path.to_string_lossy(), None, None).await;
        set_width(&db, id, width).await;
    }
    library
        .merge_versions(&[alpha, beta])
        .await
        .expect("first merge");
    assert_eq!(version_of(&db, beta).await.0, Some(alpha));

    library
        .merge_versions(&[beta, gamma])
        .await
        .expect("second merge");

    assert_eq!(version_of(&db, beta).await.0, None);
    assert_eq!(version_of(&db, gamma).await, (Some(beta), Some(key(beta))));
    let found = links_under(&db, alpha).await;
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(links_under(&db, beta).await, vec![(gamma, 3, 0)]);
}

/// A tvshows scan groups an episode's versions as `GetEpisodesGroupedByVersion`
/// does — the resolution-named file first (`OrganizeAlternateVersions`) — and
/// regroups a database that grouped them the other way round (a 12.x merge
/// or an older resolver's primary): the rows keep their ids, the version
/// is owned by, points at and is linked under the resolver's primary, and
/// the old primary lets it go.
#[tokio::test]
async fn a_tv_scan_groups_episode_versions_and_regroups_a_stored_group() {
    let tmp = tempfile::tempdir().expect("tmp");
    let tv = tmp.path().join("tv");
    let season = tv.join("Show").join("Season 1");
    std::fs::create_dir_all(&season).expect("mkdir");
    let primary_path = season.join("Show - S01E01.mkv");
    let version_path = season.join("Show - S01E01 - 1080p.mkv");
    for file in [&primary_path, &version_path] {
        std::fs::write(file, b"").expect("write");
    }
    let db = test_db().await;
    let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
    let vf: Arc<dyn VirtualFolderManager> = Arc::new(
        FerrofinVirtualFolderManager::new(tmp.path().join("default"))
            .with_item_store(persistence.clone()),
    );
    vf.add_virtual_folder(
        "Shows",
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
    let items: Arc<dyn ItemRepository> = Arc::new(FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ItemTypeLookup::new()),
    ));
    let scanner =
        LibraryScanner::new(vf, Arc::new(FerrofinFileSystem::new()), persistence).with_items(items);
    scanner.scan_all().await.expect("first scan");
    let episode = |path: &Path| {
        derive_item_id(BaseItemKind::Episode, &path.to_string_lossy()).expect("episode id")
    };
    // `Show - S01E01 - 1080p` matches the resolution rule, so it leads.
    let (primary, version) = (episode(&version_path), episode(&primary_path));
    let grouped = |db: Database| async move {
        assert_eq!(owner_of(&db, version).await, Some(primary));
        assert_eq!(owner_of(&db, primary).await, None);
        // The primary points at nothing, keyed by its own id.
        assert_eq!(version_of(&db, primary).await, (None, Some(key(primary))));
        assert_eq!(
            version_of(&db, version).await,
            (Some(primary), Some(key(primary)))
        );
        assert_eq!(links_under(&db, primary).await, vec![(version, 2, 0)]);
        let found = links_under(&db, version).await;
        assert!(found.is_empty(), "{found:?}");
    };
    grouped(db.clone()).await;
    // The group stored the other way round: the plain file leading.
    sql::query(
        r#"UPDATE "BaseItems" SET "OwnerId" = NULL, "PrimaryVersionId" = NULL,
               "PresentationUniqueKey" = ?2 WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(primary))
    .bind(key(primary))
    .execute(db.writer())
    .await
    .expect("primary");
    sql::query(r#"DELETE FROM "LinkedChildren""#)
        .execute(db.writer())
        .await
        .expect("links");
    sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "Id" = ?1"#)
        .bind(guid_to_db(primary))
        .bind(guid_to_db(version))
        .execute(db.writer())
        .await
        .expect("owner");
    sync(&db, version, &[primary], &[]).await;
    assert_eq!(owner_of(&db, primary).await, Some(version));

    scanner.scan_all().await.expect("second scan");

    grouped(db.clone()).await;
}

/// One scan's groups decide from one read: a version that moved from P's
/// group to Q's is released by P and demoted by Q, and ends up Q's in either
/// order.
#[tokio::test]
async fn a_version_moving_between_groups_in_one_sync_ends_up_in_the_new_one() {
    for reversed in [false, true] {
        let db = test_db().await;
        let (p, q, w) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        movie(&db, p, PRIMARY_PATH, None, None).await;
        movie(&db, q, "/movies/Movie/Movie - 3D.mkv", None, None).await;
        movie(&db, w, VERSION_PATH, Some(p), None).await;
        sync(&db, p, &[w], &[]).await;
        // The walk saved it owned by Q.
        movie(&db, w, VERSION_PATH, Some(q), Some(p)).await;
        let mut groups = vec![
            LocalVersionGroup {
                primary: p,
                versions: Some(Vec::new()),
                released: vec![w],
            },
            LocalVersionGroup {
                primary: q,
                versions: Some(vec![w]),
                released: Vec::new(),
            },
        ];
        if reversed {
            groups.reverse();
        }

        FerrofinItemPersistenceService::new(db.clone())
            .sync_local_versions(&groups)
            .await
            .expect("sync");

        assert!(links_under(&db, p).await.is_empty(), "reversed: {reversed}");
        assert_eq!(links_under(&db, q).await, vec![(w, 2, 0)]);
        assert_eq!(version_of(&db, w).await, (Some(q), Some(key(q))));
    }
}

/// `VideosController.MergeVersions` moves each merged item's own merged
/// versions to the chosen primary (`:238-250`), so no version is left
/// behind a version, and re-points each merged item's playlist and
/// collection entries to the primary (`RerouteLinkedChildReferencesAsync`:
/// a parent that already lists the primary drops the entry).
#[tokio::test]
async fn merge_versions_moves_linked_versions_and_reroutes_memberships() {
    let db = test_db().await;
    let library = library_manager(&db)
        .with_linked_children(Arc::new(FerrofinLinkedChildrenService::new(db.clone())));
    let persistence = FerrofinItemPersistenceService::new(db.clone());
    // Both already head a merge; the first by id is kept.
    let (primary, merged, its_version, primarys_version) = (
        Uuid::from_u128(0x51),
        Uuid::from_u128(0x52),
        Uuid::from_u128(0x53),
        Uuid::from_u128(0x54),
    );
    movie(&db, primary, "/movies/A/Movie.mkv", None, None).await;
    movie(&db, merged, "/movies/B/Movie.mkv", None, None).await;
    movie(&db, its_version, "/movies/C/Movie.mkv", None, None).await;
    movie(&db, primarys_version, "/movies/D/Movie.mkv", None, None).await;
    for (version, of) in [(its_version, merged), (primarys_version, primary)] {
        persistence
            .set_primary_version_id(version, Some(of))
            .await
            .expect("earlier merge");
    }
    let (only_merged, both) = (Uuid::from_u128(0x61), Uuid::from_u128(0x62));
    for collection in [only_merged, both] {
        persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(collection),
                type_: stored_type_name(BaseItemKind::BoxSet)
                    .expect("box set type")
                    .to_owned(),
                name: Some("Collection".to_owned()),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("collection");
    }
    link(&db, only_merged, merged, 0, 0).await;
    link(&db, both, merged, 0, 0).await;
    link(&db, both, primary, 0, 1).await;

    library
        .merge_versions(&[merged, primary])
        .await
        .expect("merge");

    assert_eq!(version_of(&db, merged).await.0, Some(primary));
    assert_eq!(
        version_of(&db, its_version).await,
        (Some(primary), Some(key(primary)))
    );
    let found = links_under(&db, merged).await;
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(
        links_under(&db, primary).await,
        vec![
            (primarys_version, 3, 0),
            (merged, 3, 1),
            (its_version, 3, 2)
        ]
    );
    assert_eq!(links_under(&db, only_merged).await, vec![(primary, 0, 0)]);
    assert_eq!(links_under(&db, both).await, vec![(primary, 0, 1)]);
}

/// A table's rows, as [`sorted_rows`] reads them.
type Rows = Vec<BTreeMap<String, String>>;

/// Every item and link that a merge leaves, then the split of it. The merged videos
/// have versions of their own, and a collection lists two of the four.
async fn merge_then_split(db: &Database) -> [[Rows; 2]; 2] {
    let library = library_manager(db)
        .with_linked_children(Arc::new(FerrofinLinkedChildrenService::new(db.clone())));
    let persistence = FerrofinItemPersistenceService::new(db.clone());
    let [primary, merged, its_version, local, collection] =
        [0x71, 0x72, 0x73, 0x74, 0x75].map(Uuid::from_u128);
    movie(db, primary, PRIMARY_PATH, None, None).await;
    movie(db, local, VERSION_PATH, Some(primary), None).await;
    movie(db, merged, "/movies/B/Movie.mkv", None, None).await;
    movie(db, its_version, "/movies/C/Movie.mkv", None, None).await;
    movie(db, collection, "/collections/Collection", None, None).await;
    sync(db, primary, &[local], &[]).await;
    persistence
        .set_primary_version_id(its_version, Some(merged))
        .await
        .expect("earlier merge");
    link(db, collection, merged, 0, 0).await;
    link(db, collection, its_version, 0, 1).await;

    library
        .merge_versions(&[merged, primary])
        .await
        .expect("merge");
    let after_merge = all_rows(db).await;
    library
        .remove_alternate_sources(primary)
        .await
        .expect("split");
    let after_split = all_rows(db).await;

    assert_ne!(after_merge, after_split);
    [after_merge, after_split]
}

/// Every item and link. Of `DateLastSaved` only whether the item was saved: the time differs.
async fn all_rows(db: &Database) -> [Rows; 2] {
    let mut items = sorted_rows(db, r#"SELECT * FROM "BaseItems""#).await;
    for item in &mut items {
        let saved = item.get_mut("DateLastSaved").expect("the column");
        if saved != "NULL" {
            "set".clone_into(saved);
        }
    }
    items.sort_unstable();
    let links = sorted_rows(db, r#"SELECT * FROM "LinkedChildren""#).await;
    [items, links]
}

mod postgres {
    use ferrofin_db::test_support::postgres::TestServer;
    use ferrofin_db::test_support::sqlite_test_db;

    #[tokio::test]
    async fn a_merge_and_a_split_leave_the_same_rows_as_on_sqlite() {
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let sqlite = super::merge_then_split(&sqlite_test_db().await).await;
        let postgres = super::merge_then_split(&server.migrated().await.open().await).await;
        assert_eq!(postgres, sqlite);
    }
}
