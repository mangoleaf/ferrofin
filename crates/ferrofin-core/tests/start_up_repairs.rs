//! The start-up repairs beside a server of the previous version, which a rolling
//! update keeps running: what it saves while a repair waits for the write lock is
//! not overwritten, and the repair sees it.

use std::time::Duration;

use ferrofin_core::item_persistence_service::backfill_missing_sort_names;
use ferrofin_core::item_type_lookup::{IdDerivation, stored_type_name};
use ferrofin_core::localization_manager::LocalizationManager;
use ferrofin_core::{FerrofinItemPersistenceService, FerrofinPeopleRepository};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::persistence::ItemPersistenceService as _;
use ferrofin_util::sort_name::{
    create_sort_name, forced_sort_key, nfd_folded_sort_name, untransliterated_sort_name,
};
use ferrofin_util::string_extensions::{get_clean_value, get_clean_value_nfd};

/// The one item, a film named `Old`. 1 is the placeholder's id.
const FILM: &str = "00000000-0000-0000-0000-000000000002";

/// How long the other server's save stays uncommitted: time for a repair that
/// reads before it takes the write lock to read the rows as they were.
const UNCOMMITTED: Duration = Duration::from_millis(300);

const SORT_NAME: &str =
    r#"SELECT "SortName" FROM "BaseItems" WHERE "Id" = '00000000-0000-0000-0000-000000000002'"#;
const NAMES: &str = r#"SELECT "CleanName" || '|' || "SortName" FROM "BaseItems"
    WHERE "Id" = '00000000-0000-0000-0000-000000000002'"#;
const CLEAN_VALUE: &str = r#"SELECT "CleanValue" FROM "ItemValues""#;

/// Opens the database at `path` as one more server would, with the schema applied.
async fn file_db(path: &std::path::Path) -> Database {
    let db = Database::connect(&format!("sqlite://{}", path.display()))
        .await
        .expect("open the database");
    db.run_migrations().await.expect("migrations apply");
    db
}

fn store(db: &Database) -> FerrofinItemPersistenceService {
    FerrofinItemPersistenceService::new(db.clone())
}

/// Sets `columns` of the film.
fn film(columns: &str) -> String {
    format!(r#"UPDATE "BaseItems" SET {columns} WHERE "Id" = '{FILM}'"#)
}

/// Leaves one item value, `value` stored as `clean`, and no item: a repair of
/// both tables then waits for the lock at the values.
fn only_value(value: &str, clean: &str) -> [String; 2] {
    [
        r#"DELETE FROM "BaseItems""#.to_owned(),
        format!(
            r#"INSERT INTO "ItemValues" ("ItemValueId", "Type", "Value", "CleanValue")
               VALUES ('{FILM}', 4, '{value}', '{clean}')"#
        ),
    ]
}

/// The text `read` finds after `before` and after `repair`, which starts while
/// the other server has not committed `save` yet.
async fn repaired<T>(
    before: &[String],
    save: String,
    read: &'static str,
    repair: impl AsyncFnOnce(&Database) -> Result<T, ServiceError>,
) -> String {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("library.db");
    let (db, other) = (file_db(&path).await, file_db(&path).await);
    store(&db)
        .save_items(&[BaseItemEntity {
            id: FILM.to_owned(),
            type_: stored_type_name(BaseItemKind::Movie)
                .expect("a stored kind")
                .to_owned(),
            name: Some("Old".to_owned()),
            ..BaseItemEntity::default()
        }])
        .await
        .expect("a film");
    for statement in before {
        sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
            .execute(db.writer())
            .await
            .expect(statement);
    }
    let mut tx = other
        .writer()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .expect("begin");
    sqlx::query(sqlx::AssertSqlSafe(save.as_str()))
        .execute(&mut *tx)
        .await
        .expect(&save);
    let (done, ()) = tokio::join!(repair(&db), async {
        tokio::time::sleep(UNCOMMITTED).await;
        tx.commit().await.expect("commit");
    });
    done.expect(&save);
    sqlx::query_scalar(read)
        .fetch_one(db.pool())
        .await
        .expect(read)
}

#[tokio::test]
async fn the_sort_name_backfill_leaves_a_saved_name() {
    let sort_name = repaired(
        &[film(r#""SortName" = NULL"#)],
        film(r#""SortName" = 'saved'"#),
        SORT_NAME,
        async |db| backfill_missing_sort_names(db).await,
    )
    .await;
    assert_eq!(sort_name, "saved");
}

/// A person's sort title is the user's, and the start-up repair of the persons
/// leaves one alone.
#[tokio::test]
async fn persons_keep_a_sort_title_that_is_just_saved() {
    let people = tempfile::tempdir().expect("a directory");
    let person = stored_type_name(BaseItemKind::Person).expect("a stored kind");
    let sort_name = repaired(
        &[film(&format!(r#""Type" = '{person}', "SortName" = 'old'"#))],
        film(r#""ForcedSortName" = 'Mine', "SortName" = 'Mine'"#),
        SORT_NAME,
        async |db| {
            FerrofinPeopleRepository::new(db.clone())
                .with_identity(
                    IdDerivation::LegacyLowercase,
                    people.path().display().to_string(),
                )
                .repair_person_items()
                .await
        },
    )
    .await;
    assert_eq!(sort_name, "Mine");
}

/// [`repaired`] with a repair that records itself as done. The other server saves
/// a new name with the key of the previous version, and `want` is the repaired key
/// of that name: a repair that had read the old name would write its key over it,
/// or leave the row out for good.
async fn assert_repaired<T>(
    before: &[String],
    save: String,
    read: &'static str,
    repair: impl AsyncFnOnce(FerrofinItemPersistenceService) -> Result<T, ServiceError>,
    want: &str,
) {
    let got = repaired(before, save, read, async |db| repair(store(db)).await);
    assert_eq!(got.await, want);
}

/// Up to 10.11 a clean name kept its punctuation.
#[tokio::test]
async fn clean_names_and_values() {
    let want = get_clean_value("Spider-Man");
    assert_repaired(
        &[film(r#""CleanName" = 'stale'"#)],
        film(r#""Name" = 'Spider-Man', "CleanName" = 'spider-man'"#),
        r#"SELECT "CleanName" FROM "BaseItems" WHERE "Name" = 'Spider-Man'"#,
        async |store| store.repair_clean_values().await,
        &want,
    )
    .await;
    assert_repaired(
        &only_value("Old", "stale"),
        r#"UPDATE "ItemValues" SET "Value" = 'Spider-Man', "CleanValue" = 'spider-man'"#.to_owned(),
        CLEAN_VALUE,
        async |store| store.repair_clean_values().await,
        &want,
    )
    .await;
}

#[tokio::test]
async fn forced_sort_names() {
    assert_repaired(
        &[film(r#""ForcedSortName" = 'Old', "SortName" = 'stale'"#)],
        film(r#""ForcedSortName" = 'New 2', "SortName" = 'new 2'"#),
        SORT_NAME,
        async |store| store.repair_forced_sort_names().await,
        &forced_sort_key("New 2"),
    )
    .await;
}

#[tokio::test]
async fn an_item_deleted_in_between_is_left_out() {
    assert_repaired(
        &[film(r#""ForcedSortName" = 'Old', "SortName" = 'stale'"#)],
        format!(r#"DELETE FROM "BaseItems" WHERE "Id" = '{FILM}'"#),
        r#"SELECT count(*) || '' FROM "BaseItems" WHERE "Name" = 'Old'"#,
        async |store| {
            let rewritten = store.repair_forced_sort_names().await?;
            assert_eq!(rewritten, 0);
            Ok(())
        },
        "0",
    )
    .await;
}

#[tokio::test]
async fn an_item_added_in_between_is_repaired_too() {
    let movie = stored_type_name(BaseItemKind::Movie).expect("a stored kind");
    assert_repaired(
        &[film(r#""ForcedSortName" = 'Old', "SortName" = 'stale'"#)],
        format!(
            r#"INSERT INTO "BaseItems"
               ("Id", "Type", "Name", "ForcedSortName", "SortName", "IsFolder", "IsInMixedFolder",
                "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
               VALUES ('00000000-0000-0000-0000-000000000003', '{movie}', 'New', 'New', 'stale',
                       FALSE, FALSE, FALSE, TRUE, FALSE, FALSE, FALSE)"#
        ),
        r#"SELECT group_concat("SortName", '|') FROM "BaseItems" WHERE "ForcedSortName" <> ''"#,
        async |store| store.repair_forced_sort_names().await,
        "old|new",
    )
    .await;
}

#[tokio::test]
async fn transliterated_sort_names() {
    let named = |name| {
        let key = untransliterated_sort_name(name);
        assert_ne!(key, create_sort_name(name));
        film(&format!(r#""Name" = '{name}', "SortName" = '{key}'"#))
    };
    assert_repaired(
        &[named("東京")],
        named("大阪"),
        SORT_NAME,
        async |store| store.repair_transliterated_sort_names().await,
        &create_sort_name("大阪"),
    )
    .await;
}

#[tokio::test]
async fn diacritic_folds() {
    // Pointed Arabic: the old fold dropped the points before both keys.
    let old = "\u{645}\u{64F}\u{62D}\u{64E}\u{645}\u{651}\u{64E}\u{62F}";
    let new = &format!("{old} 2");
    let named = |name| {
        let (clean, sort) = (get_clean_value_nfd(name), nfd_folded_sort_name(name));
        assert_ne!(clean, get_clean_value(name));
        assert_ne!(sort, create_sort_name(name));
        film(&format!(
            r#""Name" = '{name}', "CleanName" = '{clean}', "SortName" = '{sort}'"#
        ))
    };
    assert_repaired(
        &[named(old)],
        named(new),
        NAMES,
        async |store| store.repair_diacritic_folds().await,
        &format!("{}|{}", get_clean_value(new), create_sort_name(new)),
    )
    .await;
    assert_repaired(
        &only_value(old, &get_clean_value_nfd(old)),
        format!(
            r#"UPDATE "ItemValues" SET "Value" = '{new}', "CleanValue" = '{}'"#,
            get_clean_value_nfd(new)
        ),
        CLEAN_VALUE,
        async |store| store.repair_diacritic_folds().await,
        &get_clean_value(new),
    )
    .await;
}

/// The columns that make the film a `kind` without dates.
fn undated(kind: BaseItemKind) -> String {
    let kind = stored_type_name(kind).expect("a stored kind");
    format!(r#""Type" = '{kind}', "DateCreated" = NULL, "DateLastSaved" = NULL"#)
}

#[tokio::test]
async fn named_item_rows() {
    assert_repaired(
        &[film(&undated(BaseItemKind::BoxSet))],
        film(r#""Name" = 'New'"#),
        NAMES,
        async |store| store.repair_named_item_rows().await,
        "new|new",
    )
    .await;
}

#[tokio::test]
async fn container_dates() {
    assert_repaired(
        &[],
        film(&undated(BaseItemKind::PlaylistsFolder)),
        r#"SELECT count("DateCreated") || '|' || count("DateLastSaved") FROM "BaseItems""#,
        async |store| store.repair_container_dates("/data/collections").await,
        "1|1",
    )
    .await;
}

#[tokio::test]
async fn rating_levels() {
    let localization = LocalizationManager::new("US");
    let score = localization.get_rating_score("R", None).expect("a score");
    assert_repaired(
        &[film(r#""OfficialRating" = 'G'"#)],
        film(r#""OfficialRating" = 'R'"#),
        r#"SELECT coalesce(max("InheritedParentalRatingValue"), '') || '' FROM "BaseItems""#,
        async |store| store.repair_rating_levels(&localization).await,
        &score.score.to_string(),
    )
    .await;
}

#[tokio::test]
async fn series_presentation_keys() {
    let series = undated(BaseItemKind::Series);
    assert_repaired(
        &[film(&format!(
            r#"{series}, "PresentationUniqueKey" = 'stale'"#
        ))],
        film(r#""Name" = 'New'"#),
        r#"SELECT "PresentationUniqueKey" FROM "BaseItems" WHERE "Name" = 'New'"#,
        async |store| store.repair_series_presentation_keys(&[], "en").await,
        "series-new-en",
    )
    .await;
}
