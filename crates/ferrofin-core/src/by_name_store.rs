//! [`ByNameStore`] — materializes `Genre` / `MusicGenre` / `Studio` /
//! `MusicArtist` by-name item rows on demand.
//!
//! Port of `LibraryManager.CreateItemByName<T>` (`LibraryManager.cs:1289`), the
//! shared body behind `GetGenre`, `GetMusicGenre`, `GetStudio` and `GetArtist`.
//! Those are **not** read-only lookups in Jellyfin: the item lives at
//! `{metadata}/<Kind>/{name}` and, when no row matches, the C# creates the
//! directory and persists the row *as a side effect of the GET*. That is why
//! `GET /MusicGenres/{anything}` is a 200 upstream and never a 404 — the
//! controller's `if (item is null) return NotFound()` arm is unreachable here.
//!
//! Ferrofin had ported that for `Year` only ([`crate::years::YearStore`]); the
//! rest of the family 404'd. This store closes it, keeping `YearStore`'s shape:
//! derive the path, create the directory, write the row. The row write itself
//! lives in [`ItemPersistenceService::ensure_by_name_item`], which owns the id
//! rule — the id a *scan* would mint for the same name, so the two paths
//! converge on one row instead of listing the name twice.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use uuid::Uuid;

use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::persistence::ItemPersistenceService;

use crate::item_type_lookup;

/// The by-name kinds this store provisions — the four `CreateItemByName`
/// callers other than `Year`, which [`crate::years::YearStore`] owns.
pub const PROVISIONED_KINDS: &[BaseItemKind] = &[
    BaseItemKind::Genre,
    BaseItemKind::MusicGenre,
    BaseItemKind::Studio,
    BaseItemKind::MusicArtist,
];

/// The `CreationTimeUtc` and `LastWriteTimeUtc` of the directory
/// `CreateItemByName` just made, its new row's `DateCreated` and
/// `DateModified`.
///
/// # Errors
///
/// Returns an error if the directory's metadata cannot be read.
pub(crate) async fn directory_dates(
    path: &str,
) -> Result<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>), ServiceError> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| ServiceError::backend(format!("read by-name directory dates: {e}")))?;
    Ok(crate::library_scan::created_and_modified(&meta))
}

/// Creates by-name item rows (`Genre`, `MusicGenre`, `Studio`, `MusicArtist`).
#[derive(Clone)]
pub struct ByNameStore {
    persistence: Arc<dyn ItemPersistenceService>,
    roots: HashMap<BaseItemKind, PathBuf>,
}

impl std::fmt::Debug for ByNameStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByNameStore")
            .field("roots", &self.roots)
            .finish_non_exhaustive()
    }
}

impl ByNameStore {
    /// Creates the store over the item writer and the four metadata directories
    /// (`ApplicationPaths.{Genre,MusicGenre,Studio,Artists}Path`).
    #[must_use]
    pub fn new(
        persistence: Arc<dyn ItemPersistenceService>,
        genre_path: impl Into<PathBuf>,
        music_genre_path: impl Into<PathBuf>,
        studio_path: impl Into<PathBuf>,
        artists_path: impl Into<PathBuf>,
    ) -> Self {
        let roots = HashMap::from([
            (BaseItemKind::Genre, genre_path.into()),
            (BaseItemKind::MusicGenre, music_genre_path.into()),
            (BaseItemKind::Studio, studio_path.into()),
            (BaseItemKind::MusicArtist, artists_path.into()),
        ]);
        Self { persistence, roots }
    }

    /// The metadata path of `name`'s item for `kind` (`<T>.GetPath(name)`), or
    /// [`None`] for a kind this store does not provision.
    #[must_use]
    pub fn path_of(&self, kind: BaseItemKind, name: &str) -> Option<String> {
        let root = self.roots.get(&kind)?;
        Some(item_type_lookup::by_name_path(
            &root.to_string_lossy(),
            name.trim(),
        ))
    }

    /// The path a by-name item at `path` is rebased to (`GetRebasedPath`:
    /// `GetPath(Path.GetFileName(Path), false)`, the kind's metadata directory
    /// joined with the path's last component as it is, as `Path.Combine`
    /// joins them), or [`None`] for a kind this store does not provision.
    #[must_use]
    pub fn rebased_path(&self, kind: BaseItemKind, path: &str) -> Option<String> {
        let root = self.roots.get(&kind)?.to_string_lossy();
        let file_name = path.rsplit('/').next().unwrap_or(path);
        Some(item_type_lookup::path_combine(&root, file_name))
    }

    /// `CreateItemByName<T>(name)`: the id of `name`'s row for `kind`, creating
    /// the metadata directory and the row when nothing matches yet.
    ///
    /// Returns [`None`] for an unprovisioned kind or a blank name, so the caller
    /// falls through to its own behaviour.
    ///
    /// # Errors
    ///
    /// Returns an error if the row cannot be looked up or written, or the
    /// directory cannot be created or its dates read.
    pub async fn ensure(
        &self,
        kind: BaseItemKind,
        name: &str,
    ) -> Result<Option<Uuid>, ServiceError> {
        let name = name.trim();
        let Some(path) = self.path_of(kind, name).filter(|_| !name.is_empty()) else {
            return Ok(None);
        };
        if let Some(id) = self.persistence.by_name_item_id(kind, name).await? {
            return Ok(Some(id));
        }
        // `Directory.CreateDirectory(path)` before `CreateItem`, as the C#
        // does: a directory that cannot be made stores no row, so every
        // lookup of the name fails, not only the first.
        tokio::fs::create_dir_all(&path)
            .await
            .map_err(|e| ServiceError::backend(format!("create by-name directory: {e}")))?;
        let (created, modified) = directory_dates(&path).await?;
        self.persistence
            .ensure_by_name_item(kind, name, &path, created, modified)
            .await
    }

    /// Fills in the metadata `Path` of by-name rows that have none.
    ///
    /// An item's save, a scan's or an edit's, writes its `Genre`, `MusicGenre`,
    /// `Studio` and `MusicArtist` rows with their path. An older version wrote
    /// none, and neither does a save now where the ids are not Jellyfin's (no
    /// `ByNameIdentity`). Jellyfin's equivalent row always has one
    /// (`/config/metadata/MusicGenre/Jazz`), and `DtoService` emits it
    /// unconditionally.
    /// Idempotent: only `Path IS NULL` rows are read, so the steady state is one
    /// indexed probe per kind.
    ///
    /// # Errors
    ///
    /// Returns an error if a row cannot be read or written.
    pub async fn backfill_paths(&self) -> Result<usize, ServiceError> {
        let mut filled = 0;
        for &kind in PROVISIONED_KINDS {
            for (id, name) in self.persistence.by_name_rows_without_path(kind).await? {
                let Some(path) = self.path_of(kind, &name) else {
                    continue;
                };
                self.persistence.set_item_path(id, &path).await?;
                filled += 1;
            }
        }
        if filled > 0 {
            tracing::debug!(count = filled, "backfilled by-name item paths");
        }
        Ok(filled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_persistence_service::FerrofinItemPersistenceService;
    use crate::test_support::{fetch_item, test_db};

    async fn store(tmp: &tempfile::TempDir) -> (ferrofin_db::Database, ByNameStore) {
        let db = test_db().await;
        let persistence: Arc<dyn ItemPersistenceService> =
            Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let meta = tmp.path().join("metadata");
        let s = ByNameStore::new(
            persistence,
            meta.join("Genre"),
            meta.join("MusicGenre"),
            meta.join("Studio"),
            meta.join("artists"),
        );
        (db, s)
    }

    /// `MusicArtist.GetRebasedPath`: the artists directory and the stored
    /// path's file name, joined as `Path.Combine` does.
    #[rstest::rstest]
    #[case::in_place("/meta/artists/Miles Davis", "/meta/artists/Miles Davis")]
    #[case::moved("/old/metadata/artists/Miles Davis", "/meta/artists/Miles Davis")]
    #[case::raw_name("/old/artists/AC_DC", "/meta/artists/AC_DC")]
    #[case::trailing_separator("/old/artists/", "/meta/artists")]
    #[case::bare_name("Miles Davis", "/meta/artists/Miles Davis")]
    #[tokio::test]
    async fn the_rebased_path_keeps_the_file_name_under_the_artists_directory(
        #[case] path: &str,
        #[case] rebased: &str,
    ) {
        let store = ByNameStore::new(
            Arc::new(FerrofinItemPersistenceService::new(test_db().await)),
            "/meta/Genre",
            "/meta/MusicGenre",
            "/meta/Studio",
            "/meta/artists",
        );
        assert_eq!(
            store
                .rebased_path(BaseItemKind::MusicArtist, path)
                .as_deref(),
            Some(rebased)
        );
        assert_eq!(store.rebased_path(BaseItemKind::Year, path), None);
    }

    #[tokio::test]
    async fn ensure_creates_the_row_and_its_metadata_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (db, store) = store(&tmp).await;

        let id = store
            .ensure(BaseItemKind::MusicGenre, "Jazz")
            .await
            .expect("ensure")
            .expect("a row");
        assert!(tmp.path().join("metadata/MusicGenre/Jazz").is_dir());
        let row = fetch_item(&db, id).await;
        assert_eq!(
            row.type_,
            "MediaBrowser.Controller.Entities.Audio.MusicGenre"
        );
        assert_eq!(row.name.as_deref(), Some("Jazz"));
        assert_eq!(row.sort_name.as_deref(), Some("jazz"));
        assert_eq!(row.clean_name.as_deref(), Some("jazz"));
        assert_eq!(
            row.path.as_deref(),
            store.path_of(BaseItemKind::MusicGenre, "Jazz").as_deref()
        );
        assert_eq!(
            row.presentation_unique_key.as_deref(),
            Some("MusicGenre-Jazz")
        );
        // `MusicGenre : BaseItem`, not `Folder`.
        assert!(!row.is_folder);
    }

    #[tokio::test]
    async fn ensure_is_idempotent_and_covers_the_whole_family() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (_db, store) = store(&tmp).await;
        for &kind in PROVISIONED_KINDS {
            let first = store.ensure(kind, "Zzznope").await.expect("ensure");
            let second = store.ensure(kind, "Zzznope").await.expect("ensure again");
            assert!(first.is_some(), "{kind:?} is provisioned");
            assert_eq!(first, second, "{kind:?} resolves to one row");
        }
        // A kind this store does not own falls through rather than inventing a row.
        assert!(
            store
                .ensure(BaseItemKind::Movie, "Zzznope")
                .await
                .expect("ensure")
                .is_none()
        );
        assert!(
            store
                .ensure(BaseItemKind::MusicGenre, "   ")
                .await
                .expect("ensure")
                .is_none()
        );
    }

    #[tokio::test]
    async fn ensure_adopts_a_row_the_scan_already_made() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (db, store) = store(&tmp).await;
        // The shape a scan writes: a row under its own id, keyed by CleanName.
        // Written through the production upsert, which is what derives
        // `CleanName` — the column this adoption check matches on.
        let scanned = Uuid::from_u128(0x2001);
        let persistence: Arc<dyn ItemPersistenceService> =
            Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        persistence
            .save_items(&[ferrofin_db::entities::base_items::BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(scanned),
                type_: item_type_lookup::stored_type_name(BaseItemKind::Genre)
                    .expect("type")
                    .to_owned(),
                name: Some("Action".to_owned()),
                ..Default::default()
            }])
            .await
            .expect("seed");

        // Same cleaned name, different spelling — the existing row still wins,
        // so `/Genres` cannot list "Action" twice.
        assert_eq!(
            store
                .ensure(BaseItemKind::Genre, "action")
                .await
                .expect("ensure"),
            Some(scanned)
        );
        // `CreateItemByName` makes the directory only for a new item.
        assert!(!tmp.path().join("metadata/Genre").exists());
    }

    /// `CreateItemByName`'s new row takes its dates from the directory it
    /// made (`CreationTimeUtc`, `LastWriteTimeUtc`), here one left behind by
    /// a row the dead by-name sweep removed.
    #[tokio::test]
    async fn a_new_row_takes_its_directorys_dates() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (db, store) = store(&tmp).await;
        let dir = tmp.path().join("metadata/Studio/Pixar");
        std::fs::create_dir_all(&dir).expect("dir");
        let written = chrono::DateTime::parse_from_rfc3339("2020-01-02T03:04:05Z")
            .expect("date")
            .with_timezone(&chrono::Utc);
        std::fs::File::open(&dir)
            .expect("open dir")
            .set_modified(written.into())
            .expect("set mtime");

        let id = store
            .ensure(BaseItemKind::Studio, "Pixar")
            .await
            .expect("ensure")
            .expect("a row");
        let row = fetch_item(&db, id).await;
        assert_eq!(row.date_modified, Some(written), "LastWriteTimeUtc");
        assert_eq!(
            row.date_created,
            Some(written),
            "CreationTimeUtc: the older of ctime and mtime"
        );
    }

    /// `CreateItemByName` makes the directory before it writes the row, so a
    /// directory that cannot be made stores nothing and fails every lookup of
    /// the name, not only the first.
    #[tokio::test]
    async fn a_directory_that_cannot_be_made_stores_no_row() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (db, store) = store(&tmp).await;
        // A file where the MusicGenre directory belongs.
        std::fs::create_dir_all(tmp.path().join("metadata")).expect("metadata");
        std::fs::write(tmp.path().join("metadata/MusicGenre"), b"").expect("blocker");

        for attempt in 1..=2 {
            assert!(
                store
                    .ensure(BaseItemKind::MusicGenre, "Jazz")
                    .await
                    .is_err(),
                "attempt {attempt} fails"
            );
        }
        let rows = crate::test_support::item_repository_over(db)
            .get_item_list(&ferrofin_traits::options::InternalItemsQuery {
                names: vec!["Jazz".to_owned()],
                include_item_types: vec![BaseItemKind::MusicGenre],
                ..ferrofin_traits::options::InternalItemsQuery::default()
            })
            .await
            .expect("rows");
        assert!(rows.is_empty(), "no row without its directory");
    }

    #[tokio::test]
    async fn ensures_id_is_the_one_a_later_scan_would_mint() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (db, store) = store(&tmp).await;
        let lazy = store
            .ensure(BaseItemKind::Genre, "Zzznope")
            .await
            .expect("ensure")
            .expect("a row");
        // Now content carrying that genre is scanned. The convergence rule:
        // with no identity wired, the value's `ItemValueId` IS the row's id
        // (with one, both mint the derived id), so the scan's by-name insert is
        // a no-op instead of a second "Zzznope" in `/Genres`.
        let movie = Uuid::from_u128(0x3001);
        crate::test_support::seed_named_item(&db, movie, BaseItemKind::Movie, "A Movie").await;
        crate::test_support::seed_item_genre(&db, movie, "Zzznope").await;
        let rows = crate::test_support::item_repository_over(db.clone())
            .get_item_list(&ferrofin_traits::options::InternalItemsQuery {
                names: vec!["Zzznope".to_owned()],
                include_item_types: vec![BaseItemKind::Genre],
                ..ferrofin_traits::options::InternalItemsQuery::default()
            })
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1, "one Genre row for the name, not two");
        assert_eq!(rows[0].id, ferrofin_db::store::guid_to_db(lazy));
    }

    #[tokio::test]
    async fn backfill_paths_fills_scanner_written_rows_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (db, store) = store(&tmp).await;
        let id = Uuid::from_u128(0x2001);
        crate::test_support::seed_named_item(&db, id, BaseItemKind::Genre, "Action").await;
        assert_eq!(store.backfill_paths().await.expect("backfill"), 1);
        let row = fetch_item(&db, id).await;
        assert_eq!(
            row.path.as_deref(),
            store.path_of(BaseItemKind::Genre, "Action").as_deref()
        );
        // Idempotent: the second pass has nothing left to fill.
        assert_eq!(store.backfill_paths().await.expect("backfill"), 0);
    }

    /// The rows a save makes for an item's artists, genres and studios have the
    /// path the backfill would give them, stored as it stores it.
    #[tokio::test]
    async fn a_saved_values_row_has_the_path_of_the_backfill() {
        use ferrofin_traits::system::ServerApplicationPaths as _;
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = test_db().await;
        let paths = crate::app_paths::test_paths(tmp.path());
        let mode = item_type_lookup::IdDerivation::Jellyfin {
            program_data_path: Some(paths.data_path()),
        };
        let identity = item_type_lookup::ByNameIdentity::new(
            &mode,
            paths.genre_path(),
            paths.music_genre_path(),
            paths.studio_path(),
            paths.artists_path(),
        )
        .expect("identity");
        let virtual_paths =
            crate::virtual_paths::VirtualPathExpander::from_paths(Arc::clone(&paths));
        let persistence: Arc<dyn ItemPersistenceService> = Arc::new(
            FerrofinItemPersistenceService::new(db.clone())
                .with_by_name_identity(Some(identity.clone()))
                .with_virtual_paths(virtual_paths.clone()),
        );
        let store = ByNameStore::new(
            Arc::clone(&persistence),
            paths.genre_path(),
            paths.music_genre_path(),
            paths.studio_path(),
            paths.artists_path(),
        );
        let names = ["AC/DC", " Rock. "];
        for (id, kind) in [(11, BaseItemKind::Movie), (12, BaseItemKind::Audio)] {
            let id = Uuid::from_u128(id);
            crate::test_support::seed_named_item(&db, id, kind, "item").await;
            let values: Vec<_> = names
                .iter()
                .flat_map(|name| [0, 2, 3].map(|value_type| (value_type, (*name).to_owned())))
                .collect();
            persistence
                .save_item_values(id, &values)
                .await
                .expect("values");
        }
        for kind in [
            BaseItemKind::Genre,
            BaseItemKind::MusicGenre,
            BaseItemKind::Studio,
            BaseItemKind::MusicArtist,
        ] {
            for name in names {
                let row = fetch_item(&db, identity.id(kind, name).expect("id")).await;
                let path = store.path_of(kind, name).expect("path");
                assert_eq!(row.path, Some(virtual_paths.reverse(&path)), "{kind:?}");
            }
        }
        assert_eq!(store.backfill_paths().await.expect("backfill"), 0);
    }
}
