//! One-shot boot repairs that port Jellyfin 12.0's code migrations for the
//! data a schema migration cannot compute — the routines under
//! `Jellyfin.Server/Migrations/Routines/2026*` that touch linked children,
//! extras and version groups, and the one that sweeps the extracted data
//! left on disk for items no longer stored.
//!
//! Each repair is keyed in `FerrofinMeta` (or on the adoption record) and runs
//! once per database; a second boot is a no-op. They run on every path — a
//! fresh database, an upgraded install, an adopted 10.11.8 or 12.0 database —
//! and are written so a database that is already in the 12.0 state is left
//! alone (an adopted 12.0 database went through the real routines in Jellyfin).
//!
//! On PostgreSQL only [`rebase_program_data_paths`] does anything: the others repair
//! what Jellyfin or an earlier Ferrofin left in a SQLite file, and none of that
//! reaches a PostgreSQL database ([`ferrofin_db::repair_markers`] says why). Their
//! markers are written there all the same ([`once_on_sqlite`]), so that nothing is
//! repaired either once the database is copied back to SQLite.
//!
//! A repair runs while the previous version can still be writing: the chart's
//! default rolling update keeps the old pod up until this boot is ready. A row
//! saved after a repair ran stays as it was, so read "Migrations and one-shot
//! repairs" in `CONTRIBUTING.md` before adding one.

use std::path::{Path, PathBuf};

use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::playback::UserDataEntity;
use ferrofin_db::sql::{self, Backend};
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::collections::PlaylistManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_util::string_extensions::ordinal_ignore_case_key;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use uuid::Uuid;

use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_traits::library::{LibraryManager, VirtualFolderManager};
use ferrofin_traits::options::DeleteOptions;
use ferrofin_traits::persistence::{ItemRekey, ItemUserWeight};
use ferrofin_traits::system::PathManager;

use crate::db_error::db_err;
use crate::item_data::{
    LINKED_ALTERNATE_VERSION, LOCAL_ALTERNATE_VERSION, import_membership, item_by_path, parse_data,
    read_linked_children, resolve_linked_child,
};
use crate::item_data_cleanup::ItemDataCleanup;
use crate::item_folders::{MovedFolders, move_item_folders};
use crate::item_persistence_service::{
    FerrofinItemPersistenceService, REPAIR_PARTITION, RekeyKind, alternate_version_child_type,
    detach_user_data, move_user_data, rekey_rows, rekey_rows_at, user_weights,
};
use crate::item_type_lookup::{
    ByNameIdentity, IdDerivation, derive_item_id_with, kind_from_type_name,
    legacy_virtual_season_id, stored_type_name, virtual_season_id,
};
use crate::library_scan::{SeasonNames, rekey_source};
use crate::virtual_paths::VirtualPathExpander;
use ferrofin_traits::persistence::ItemPersistenceService;

/// The placeholder item 12.0's `AddForeignKeyToOwnerId` re-points dangling
/// owners at, and `CleanupOrphanedExtras` then deletes the owned rows of.
const PLACEHOLDER_ID: &str = "00000000-0000-0000-0000-000000000001";

/// Runs every repair in this module, in upstream's order. The rows they
/// delete are noted for [`cleanup_deleted_item_data`], which the composition
/// root runs once the server's directories are known.
///
/// # Errors
/// Returns [`ServiceError`] if a repair's queries fail.
pub async fn run_all(db: &Database, paths: &VirtualPathExpander) -> Result<(), ServiceError> {
    // This repair is a step of the SQLite migrations, which leaves its marker.
    // PostgreSQL's migrations have no such step, so the marker is written here.
    once_on_sqlite(db, ferrofin_db::repair_markers::NORMALIZED_USERNAMES).await?;
    let imported = import_membership_once(db, paths).await?;
    if imported > 0 {
        tracing::info!(
            rows = imported,
            "imported playlist/collection/version membership from Data JSON"
        );
    }
    let reunited = reunite_split_versions(db).await?;
    if reunited > 0 {
        tracing::info!(
            versions = reunited,
            "reunited local versions a Ferrofin 1.0 scan split off"
        );
    }
    let removed = cleanup_orphaned_extras(db).await?;
    if removed > 0 {
        tracing::info!(
            items = removed,
            "removed extras whose owner no longer exists"
        );
    }
    let fixed = fix_owner_id_relationships(db).await?;
    if fixed > 0 {
        tracing::info!(items = fixed, "repaired OwnerId relationships");
    }
    let linked = backfill_alternate_version_links(db).await?;
    if linked > 0 {
        tracing::info!(
            rows = linked,
            "backfilled alternate-version links from PrimaryVersionId"
        );
    }
    let (repaired, promoted) = repair_alternate_version_links(db).await?;
    if repaired + promoted > 0 {
        tracing::info!(
            repaired,
            promoted,
            "repaired alternate-version primaries from LinkedChildren"
        );
    }
    let artists = merge_duplicate_music_artists(db).await?;
    if artists > 0 {
        tracing::info!(items = artists, "merged case-only duplicate music artists");
    }
    let people = merge_duplicate_people(db).await?;
    if people > 0 {
        tracing::info!(items = people, "merged case-only duplicate people");
    }
    // Upstream's 20260729, after the duplicate-path fold and the 20260508
    // merges, on the boot that imported a 10.11 database; before the state's
    // `save_playlist_xml_once` rewrites a `playlist.xml` from the database.
    restore_playlist_children_once(db, paths).await?.log();
    // After the merges, which fold rows of one item under several keys (as
    // upstream's 20260508 merges run before its 20260912 harmonize); it logs
    // its own summary, which needs the group count too.
    harmonize_conflicting_user_data(db).await?;
    let stripped = strip_embedded_linked_children(db).await?;
    if stripped > 0 {
        tracing::info!(
            items = stripped,
            "dropped dead LinkedChildren/ExtraIds keys from serialized item data"
        );
    }
    let retyped = retype_merged_version_links(db).await?;
    if retyped > 0 {
        tracing::info!(
            rows = retyped,
            "re-typed merged version links as linked alternate versions"
        );
    }
    let renamed = sync_child_parent_names(db).await?;
    if renamed > 0 {
        tracing::info!(
            items = renamed,
            "synced seasons' and episodes' series and season names with their parents"
        );
    }
    Ok(())
}

/// Ferrofin before 1.4.0 saved an episode or season with the series name its
/// folder gave (`Show.2026` → "Show 2026") and never updated it when a
/// provider renamed the series; upstream's `BeforeSaveInternal` keeps a
/// child's `SeriesName` (an episode's `SeasonName`) equal to its parent's
/// `Name`, and scan saves now do too. This brings the rows saved before into
/// line, stamping `DateLastSaved` so clients refetch them. Runs once per
/// database; an adopted Jellyfin database is already in line and changes
/// nothing.
///
/// Returns the number of rows changed.
///
/// # Errors
/// Returns [`ServiceError`] if an update fails.
pub async fn sync_child_parent_names(db: &Database) -> Result<u64, ServiceError> {
    const KEY: &str = "child_parent_names_synced_v140";
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let now = ferrofin_db::store::datetime_to_db(chrono::Utc::now());
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let mut changed = 0;
    for (name, parent) in [("SeriesName", "SeriesId"), ("SeasonName", "SeasonId")] {
        let sql = format!(
            r#"UPDATE "BaseItems" SET "{name}" = parent."Name", "DateLastSaved" = ?1
               FROM "BaseItems" AS parent
               WHERE parent."Id" = "BaseItems"."{parent}"
                 AND nullif(parent."Name", '') IS NOT NULL
                 AND "BaseItems"."{name}" IS NOT parent."Name""#
        );
        changed += sql::query(sql::AssertSqlSafe(sql))
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
    }
    tx.commit().await.map_err(db_err)?;
    done(db, KEY).await?;
    Ok(changed)
}

/// Whether `key` still has to run.
async fn once(db: &Database, key: &str) -> Result<bool, ServiceError> {
    Ok(db.meta_get(key).await?.is_none())
}

/// [`once`], for a repair of what only a SQLite database can hold. On PostgreSQL
/// it leaves the marker, as the repair does where it finds nothing, and answers
/// that nothing has to run. A new repair takes [`once`] and works on both, unless
/// its data cannot exist on PostgreSQL ("Migrations and one-shot repairs" in
/// `CONTRIBUTING.md`).
///
/// A repair that fails or stops short, and so leaves no marker, has to end the
/// start or say so to it. The start is then not recorded, and `database copy`
/// refuses the database, which would never be repaired on PostgreSQL.
async fn once_on_sqlite(db: &Database, key: &str) -> Result<bool, ServiceError> {
    let owed = once(db, key).await?;
    if owed && db.backend() == Backend::Postgres {
        done(db, key).await?;
        return Ok(false);
    }
    Ok(owed)
}

async fn done(db: &Database, key: &str) -> Result<(), ServiceError> {
    Ok(db.meta_set(key, "1").await?)
}

/// Whether the one-shot repair under `key` is marked done. Once it has run,
/// one that stopped short (it warned, and the next boot runs it again) is not.
async fn finished(db: &Database, key: &str) -> Result<bool, ServiceError> {
    Ok(!once(db, key).await?)
}

/// A row [`import_membership_once`] reads: `Id`, `Type`, `Path`, `IsFolder`, `Data`.
type ImportRow = (String, String, Option<String>, bool, Option<String>);

/// The one-shot port of `MigrateLinkedChildren`'s data move for a database
/// **newly adopted from 10.11.8** — the only case where the `Data` JSON is the
/// truth about membership. It reads `LinkedChildren` from every playlist/box
/// set and `LocalAlternateVersions` / `LinkedAlternateVersions` from every
/// video, writes the rows, and flips the adoption record's flag in the same
/// transaction. Runs for every 10.11.x generation (10.11.8 through
/// 10.11.11). A 12.0 adoption, a Ferrofin-native database and an install
/// adopted before the record existed have no such record and are skipped.
/// `paths` expands a container's stored `%AppDataPath%` path, which entries
/// relative to the container resolve against. Its commit also leaves
/// [`restore_playlist_children_once`] owed, which fills a playlist left with no
/// rows from its `playlist.xml`.
///
/// Returns the number of rows written from `Data`.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn import_membership_once(
    db: &Database,
    paths: &VirtualPathExpander,
) -> Result<usize, ServiceError> {
    let Some(state) = db.adoption_state().await? else {
        return Ok(0);
    };
    // Every 10.11.x release keeps membership only in `Data` JSON; 12.0's
    // `LinkedChildren` rows are the store and its JSON is frozen.
    if !state.generation.starts_with("10.11.") || state.membership_import_done {
        return Ok(0);
    }
    let playlist = stored_type_name(BaseItemKind::Playlist).unwrap_or_default();
    let boxset = stored_type_name(BaseItemKind::BoxSet).unwrap_or_default();
    let video_types = [
        stored_type_name(BaseItemKind::Video).unwrap_or_default(),
        stored_type_name(BaseItemKind::Movie).unwrap_or_default(),
        stored_type_name(BaseItemKind::Episode).unwrap_or_default(),
    ];
    let rows: Vec<ImportRow> = sql::query_as(
        r#"SELECT "Id", "Type", "Path", "IsFolder", "Data" FROM "BaseItems"
           WHERE "Data" IS NOT NULL AND "Type" IN (?1, ?2, ?3, ?4, ?5)"#,
    )
    .bind(playlist)
    .bind(boxset)
    .bind(video_types[0])
    .bind(video_types[1])
    .bind(video_types[2])
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;

    // Reads before it writes: lock first (see `Database::writer`).
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let mut written = 0usize;
    let mut dropped = 0usize;
    for (id, type_, path, is_folder, data) in rows {
        let map = parse_data(data.as_deref());
        if type_ == playlist || type_ == boxset {
            if map.contains_key("LinkedChildren") {
                // Relative entries resolve against the container's real
                // location: its own folder, or a file's directory.
                let path = path.map(|p| paths.expand(&p));
                let folder = if is_folder {
                    path
                } else {
                    path.and_then(|p| {
                        Path::new(&p)
                            .parent()
                            .map(|d| d.to_string_lossy().into_owned())
                    })
                };
                let done = import_membership(
                    &mut tx,
                    &id,
                    folder.as_deref(),
                    type_ == playlist,
                    &map,
                    paths,
                )
                .await?;
                written += done.written;
                dropped += done.dropped;
            }
        } else {
            written += import_video_alternate_versions(&mut tx, &id, &map, paths).await?;
        }
    }
    // Upstream's `RestorePlaylistChildrenFromMetadata` runs later in the same
    // migration pass: [`run_all`] runs it at that point on this boot, keyed by
    // this marker, which commits with the flag.
    sql::query(r#"INSERT OR REPLACE INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, '1')"#)
        .bind(RESTORE_PLAYLISTS_KEY)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sql::query(r#"UPDATE "FerrofinAdoption" SET "MembershipImportDone" = 1"#)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    if dropped > 0 {
        tracing::warn!(dropped, "dropped unresolvable LinkedChildren entries");
    }
    Ok(written)
}

/// The `FerrofinMeta` key [`import_membership_once`] sets for
/// [`restore_playlist_children_once`], which clears it.
const RESTORE_PLAYLISTS_KEY: &str = "restore_playlist_children_pending_v1";

/// What [`restore_playlist_children_once`] did, for its two log lines.
#[derive(Debug, Default, PartialEq, Eq)]
struct RestoredPlaylists {
    /// Playlists given entries, and the entries written.
    playlists: usize,
    entries: usize,
    /// `playlist.xml` paths no item has.
    unresolved: usize,
    /// Playlists left as they are with fewer entries than their file lists.
    short: usize,
    /// Files that could not be read or do not parse.
    unreadable: usize,
}

impl RestoredPlaylists {
    fn log(&self) {
        if self.entries > 0 {
            tracing::info!(
                entries = self.entries,
                playlists = self.playlists,
                "restored the entries of empty playlists from their playlist.xml"
            );
        }
        if self.unresolved + self.short + self.unreadable > 0 {
            tracing::warn!(
                unresolved = self.unresolved,
                short = self.short,
                unreadable = self.unreadable,
                "playlist.xml entries not restored: paths no item has, playlists that still hold \
                 fewer entries than their file lists (check them by hand), files that do not \
                 read (each one is logged at debug)"
            );
        }
    }
}

/// `RestorePlaylistChildrenFromMetadata.ReadEntryPaths`: the `<Path>` that
/// first follows each `<PlaylistItem>` element anywhere in the document,
/// trimmed, blank ones left out, read as a stream up to the first malformed
/// spot (a truncated file keeps the entries before it); and whether the whole
/// document read.
fn playlist_entry_paths(xml: &str) -> (Vec<String>, bool) {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let (mut paths, mut in_entry, mut open, mut root) = (Vec::new(), false, 0_usize, false);
    loop {
        let (element, empty) = match reader.read_event() {
            Ok(Event::Start(e)) => {
                open += 1;
                root = true;
                (e, false)
            }
            Ok(Event::Empty(e)) => {
                root = true;
                (e, true)
            }
            Ok(Event::End(_)) => {
                open = open.saturating_sub(1);
                continue;
            }
            // No root, or an element left open: `XmlReader`'s unexpected end
            // of file.
            Ok(Event::Eof) => return (paths, root && open == 0),
            // An entity XML does not define.
            Ok(Event::GeneralRef(e))
                if quick_xml::escape::unescape(&format!("&{};", e.as_ref())).is_err() =>
            {
                return (paths, false);
            }
            // `DtdProcessing.Prohibit`.
            Ok(Event::DocType(_)) | Err(_) => return (paths, false),
            Ok(_) => continue,
        };
        // `XmlReader` checks an element's attributes as it reads it.
        if element.attributes().any(|attribute| attribute.is_err()) {
            return (paths, false);
        }
        match element.name().as_ref() {
            "PlaylistItem" => in_entry = true,
            "Path" if in_entry => {
                in_entry = false;
                // shortcut: the text is read raw, so a CDATA section, a
                // comment or a child element in `<Path>` is kept as markup
                // where `XmlReader` would read or refuse it; Jellyfin's
                // `XmlWriter` writes only escaped text, so upgrade only if a
                // writer ever does.
                let value = if empty {
                    String::new()
                } else {
                    // Through its end tag.
                    open -= 1;
                    let Ok(raw) = reader.read_text(element.name()) else {
                        return (paths, false);
                    };
                    let Ok(text) = quick_xml::escape::unescape(&raw) else {
                        return (paths, false);
                    };
                    text.into_owned()
                };
                if !value.trim().is_empty() {
                    paths.push(value.trim().to_owned());
                }
            }
            _ => {}
        }
    }
}

/// The playlists [`restore_playlist_children_once`] may fill: each one's id,
/// `playlist.xml` and the paths it lists, read before the write. A file that
/// does not read, or not whole, counts in `done`.
async fn listed_playlist_entries(
    db: &Database,
    paths: &VirtualPathExpander,
    done: &mut RestoredPlaylists,
) -> Result<Vec<(String, PathBuf, Vec<String>)>, ServiceError> {
    let playlists: Vec<(String, String)> = sql::query_as(
        r#"SELECT "Id", "Path" FROM "BaseItems" WHERE "Type" = ?1 AND "Path" IS NOT NULL
           ORDER BY rowid"#,
    )
    .bind(stored_type_name(BaseItemKind::Playlist).unwrap_or_default())
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    let mut listed = Vec::new();
    for (id, path) in playlists {
        let folder = paths.expand(&path);
        let file = ferrofin_providers::playlist_xml_path(&folder, false);
        if !Path::new(&folder).is_dir() || !file.is_file() {
            continue;
        }
        let item_id = id.to_ascii_lowercase();
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::debug!(%err, %item_id, path = %file.display(), "could not read playlist.xml");
                done.unreadable += 1;
                continue;
            }
        };
        // Upstream keeps the entries read before a malformed spot.
        let (entries, clean) = playlist_entry_paths(&ferrofin_providers::decode_playlist(&bytes));
        if !clean {
            tracing::debug!(%item_id, path = %file.display(), "playlist.xml does not read whole");
            done.unreadable += 1;
        }
        if !entries.is_empty() {
            listed.push((id, file, entries));
        }
    }
    Ok(listed)
}

/// 12.0's `RestorePlaylistChildrenFromMetadata`
/// (`20260729120000_RestorePlaylistChildrenFromMetadata.cs`), once, on the
/// boot whose [`import_membership_once`] imported a 10.11 database, at
/// upstream's point in [`run_all`] (after the duplicate-path fold and the
/// merges, before `save_playlist_xml_once` rewrites a file from the database):
/// a playlist whose folder holds a `playlist.xml` and which has no
/// `LinkedChildren` row gets a `Manual` row per `<PlaylistItem><Path>` that is
/// exactly an item's `Path`, in file order from 0. A playlist that still has
/// rows is left alone (merging could bring back what a user removed), and so
/// is a playlist file (`.m3u`), which the scan reads. The files are read
/// before the write; the rows and the marker's removal commit together.
///
/// Upstream's `MigrateLinkedChildren` also removes the 10.11 items whose files
/// are gone before this runs; here that sweep (`sweep_missing_items`) runs
/// later in the boot, so an entry naming such an item is restored and then
/// deleted with it, leaving a gap in `SortOrder` where upstream counts the
/// entry as unresolved.
async fn restore_playlist_children_once(
    db: &Database,
    paths: &VirtualPathExpander,
) -> Result<RestoredPlaylists, ServiceError> {
    let mut done = RestoredPlaylists::default();
    if db.meta_get(RESTORE_PLAYLISTS_KEY).await?.is_none() {
        return Ok(done);
    }
    let listed = listed_playlist_entries(db, paths, &mut done).await?;
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    for (id, file, entries) in listed {
        // `None`: the other version deleted the playlist since it was read.
        let children: Option<i64> = sql::query_scalar(
            r#"SELECT (SELECT COUNT(*) FROM "LinkedChildren" WHERE "ParentId" = p."Id")
               FROM "BaseItems" p WHERE p."Id" = ?1"#,
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(children) = children else {
            continue;
        };
        if children > 0 {
            if entries.len() > usize::try_from(children).unwrap_or(usize::MAX) {
                tracing::debug!(
                    item_id = %id.to_ascii_lowercase(),
                    children,
                    listed = entries.len(),
                    path = %file.display(),
                    "a playlist holds fewer entries than its playlist.xml lists; not restored"
                );
                done.short += 1;
            }
            continue;
        }
        let mut order = 0_i64;
        for entry in &entries {
            // Upstream's map takes the first row of each `Path`, as stored.
            let child: Option<String> = sql::query_scalar(
                r#"SELECT "Id" FROM "BaseItems" WHERE "Path" = ?1 ORDER BY rowid LIMIT 1"#,
            )
            .bind(entry)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
            let Some(child) = child else {
                tracing::debug!(item_id = %id.to_ascii_lowercase(), path = %entry, "no item has this playlist.xml path");
                done.unresolved += 1;
                continue;
            };
            sql::query(
                r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
                   VALUES (?1, ?2, ?3, ?4)"#,
            )
            .bind(&id)
            .bind(order)
            .bind(child)
            .bind(i32::from(ferrofin_db::enums::LinkedChildType::Manual))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            order += 1;
        }
        if order > 0 {
            tracing::debug!(item_id = %id.to_ascii_lowercase(), entries = order, "restored a playlist's entries");
            done.playlists += 1;
            done.entries += usize::try_from(order).unwrap_or_default();
        }
    }
    sql::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" = ?1"#)
        .bind(RESTORE_PLAYLISTS_KEY)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(done)
}

/// `MigrateLinkedChildren.ProcessVideoAlternateVersions`: `LocalAlternateVersions`
/// (path strings → `ChildType 2`) then `LinkedAlternateVersions` (linked-child
/// objects → `ChildType 3`, resolved by [`resolve_linked_child`] with no
/// containing folder), one shared ordinal counter; a pair already present is
/// left alone (local beats linked), a linked version pointing at an item the
/// parent owns is skipped.
async fn import_video_alternate_versions(
    tx: &mut sql::Conn<'_>,
    parent_db: &str,
    map: &Map<String, Value>,
    virtual_paths: &VirtualPathExpander,
) -> Result<usize, ServiceError> {
    let mut candidates: Vec<(String, i64)> = Vec::new();
    if let Some(paths) = map.get("LocalAlternateVersions").and_then(Value::as_array) {
        for path in paths.iter().filter_map(Value::as_str) {
            if path.is_empty() {
                continue;
            }
            if let Some(child) = item_by_path(tx, path, virtual_paths).await? {
                candidates.push((child, LOCAL_ALTERNATE_VERSION));
            } else {
                tracing::warn!(
                    path,
                    item_id = %parent_db.to_ascii_lowercase(),
                    "could not resolve LocalAlternateVersion path"
                );
            }
        }
    }
    let mut linked_map = Map::new();
    if let Some(v) = map.get("LinkedAlternateVersions") {
        linked_map.insert("LinkedChildren".to_owned(), v.clone());
    }
    for child in read_linked_children(&linked_map) {
        if let Some(child_db) = resolve_linked_child(tx, &child, None, virtual_paths).await? {
            candidates.push((child_db, LINKED_ALTERNATE_VERSION));
        } else {
            tracing::warn!(
                item_id = %parent_db.to_ascii_lowercase(),
                "could not resolve LinkedAlternateVersion child"
            );
        }
    }
    let mut written = 0usize;
    for (child_db, child_type) in candidates {
        if child_type == LINKED_ALTERNATE_VERSION {
            let owned: Option<i64> = sql::query_scalar(
                r#"SELECT 1 FROM "BaseItems" WHERE "Id" = ?1 AND "OwnerId" = ?2"#,
            )
            .bind(&child_db)
            .bind(parent_db)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
            if owned.is_some() {
                continue;
            }
        }
        let exists: Option<i64> = sql::query_scalar(
            r#"SELECT 1 FROM "LinkedChildren" WHERE "ParentId" = ?1 AND "ChildId" = ?2"#,
        )
        .bind(parent_db)
        .bind(&child_db)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        if exists.is_some() {
            continue;
        }
        append_link(tx, parent_db, &child_db, child_type).await?;
        written += 1;
    }
    Ok(written)
}

async fn append_link(
    tx: &mut sql::Conn<'_>,
    parent_db: &str,
    child_db: &str,
    child_type: i64,
) -> Result<(), ServiceError> {
    sql::query(
        r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
           VALUES (?1,
               (SELECT COALESCE(MAX("SortOrder"), -1) + 1 FROM "LinkedChildren" WHERE "ParentId" = ?1),
               ?2, ?3)"#,
    )
    .bind(parent_db)
    .bind(child_db)
    .bind(child_type)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// `CleanupOrphanedExtras`: delete every item whose `OwnerId` is the
/// placeholder — where 0032 (`AddForeignKeyToOwnerId`) re-pointed owners that
/// no longer exist. Links are cleared first; the rows' children cascade.
/// The deleted rows' folders go later in the boot
/// ([`cleanup_deleted_item_data`]).
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn cleanup_orphaned_extras(db: &Database) -> Result<usize, ServiceError> {
    const KEY: &str = "cleanup_orphaned_extras_v12";
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let ids: Vec<String> =
        sql::query_scalar(r#"SELECT "Id" FROM "BaseItems" WHERE "OwnerId" = ?1 AND "Id" <> ?1"#)
            .bind(PLACEHOLDER_ID)
            .fetch_all(db.pool())
            .await
            .map_err(db_err)?;
    let parsed = ids
        .iter()
        .map(|id| Uuid::parse_str(id).map_err(|e| ServiceError::Backend(e.to_string())))
        .collect::<Result<Vec<_>, _>>()?;
    let persistence = FerrofinItemPersistenceService::new(db.clone());
    // Every row the delete takes (descendants and owned extras too) is noted
    // before it goes, for [`cleanup_deleted_item_data`].
    let closure = persistence.deletion_closure(&parsed).await?;
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    note_deleted_rows(&mut tx, closure.into_iter().map(DeletedRow::from).collect()).await?;
    tx.commit().await.map_err(db_err)?;
    persistence.delete_items(&parsed).await?;
    done(db, KEY).await?;
    Ok(ids.len())
}

/// `FixIncorrectOwnerIdRelationships` steps 1–4. Step 1: items sharing a
/// `Path` are de-duplicated — the keeper has direct children, else owns
/// extras, else is not a plain `Folder`, else is the newest; the rest are
/// deleted. Step 2: a video/movie that is not an extra but has an owner that
/// is itself a video/movie, or no longer exists, loses its `OwnerId` —
/// unless it is that owner's local version or stacked part (a
/// data-preserving divergence, see the step). Step 3: an orphaned extra is
/// re-attached to the lowest-`Id` video/movie whose path starts with the
/// extra's directory, literally and ignoring case (`StartsWith(dir,
/// OrdinalIgnoreCase)`), else loses its owner; one with no path is left alone.
/// Step 4: every version link's child gets `PrimaryVersionId = ParentId`.
/// The rows step 1 deletes lose their folders later in the boot
/// ([`cleanup_deleted_item_data`]), all but the trickplay folder beside the
/// media, which is the keeper's.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn fix_owner_id_relationships(db: &Database) -> Result<usize, ServiceError> {
    const KEY: &str = ferrofin_db::repair_markers::OWNER_ID_RELATIONSHIPS;
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let video = stored_type_name(BaseItemKind::Video).unwrap_or_default();
    let movie = stored_type_name(BaseItemKind::Movie).unwrap_or_default();
    let folder = stored_type_name(BaseItemKind::Folder).unwrap_or_default();
    // Reads before it writes: lock first (see `Database::writer`).
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let deleted = dedupe_paths(&mut tx, folder).await?;
    // Step 2: videos/movies (not extras) owned by a video/movie or by nothing
    // — except the owner's own local versions and stacked parts (its
    // `LocalAlternateVersions` / `AdditionalParts` paths, or a `ChildType` 2
    // link), which 12.x's scanner owns by that video again on its next pass
    // (`LibraryManager.ResolveAlternateVersion`, `LibraryManager.cs:865-922`;
    // `Video.RefreshMetadataForOwnedVideo`, `Video.cs:670-691`): upstream
    // clears their owner here and its scan sets it back, Ferrofin keeps it
    // and [`rehome_local_versions`] completes the shape.
    let cleared = sql::query(
        r#"UPDATE "BaseItems" SET "OwnerId" = NULL
           WHERE "OwnerId" IS NOT NULL
             AND ("ExtraType" IS NULL OR "ExtraType" = 0)
             AND "Type" IN (?1, ?2)
             AND (
               "OwnerId" NOT IN (SELECT "Id" FROM "BaseItems")
               OR "OwnerId" IN (SELECT "Id" FROM "BaseItems" WHERE "Type" IN (?1, ?2))
             )
             AND NOT EXISTS (
               SELECT 1 FROM "LinkedChildren" lc
               WHERE lc."ParentId" = "BaseItems"."OwnerId" AND lc."ChildId" = "BaseItems"."Id"
                 AND lc."ChildType" = 2)
             AND NOT EXISTS (
               SELECT 1 FROM "BaseItems" o,
                    json_each(CASE WHEN json_valid(o."Data") THEN o."Data" ELSE '{}' END,
                              '$.LocalAlternateVersions') v
               WHERE o."Id" = "BaseItems"."OwnerId" AND v."value" = "BaseItems"."Path")
             AND NOT EXISTS (
               SELECT 1 FROM "BaseItems" o,
                    json_each(CASE WHEN json_valid(o."Data") THEN o."Data" ELSE '{}' END,
                              '$.AdditionalParts') v
               WHERE o."Id" = "BaseItems"."OwnerId" AND v."value" = "BaseItems"."Path")"#,
    )
    .bind(video)
    .bind(movie)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    let reassigned = reattach_orphaned_extras(&mut tx, video, movie).await?;
    // Step 4: the pointer follows the link.
    let pointed = sql::query(
        r#"UPDATE "BaseItems" SET "PrimaryVersionId" = (
               SELECT lc."ParentId" FROM "LinkedChildren" lc
               WHERE lc."ChildId" = "BaseItems"."Id" AND lc."ChildType" IN (2, 3)
               ORDER BY lc."ParentId", lc."SortOrder" LIMIT 1)
           WHERE "Id" IN (SELECT "ChildId" FROM "LinkedChildren" WHERE "ChildType" IN (2, 3))
             AND ("PrimaryVersionId" IS NULL OR "PrimaryVersionId" NOT IN (
               SELECT lc."ParentId" FROM "LinkedChildren" lc
               WHERE lc."ChildId" = "BaseItems"."Id" AND lc."ChildType" IN (2, 3)))"#,
    )
    .execute(&mut *tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    tx.commit().await.map_err(db_err)?;
    done(db, KEY).await?;
    Ok(usize::try_from(cleared + pointed).unwrap_or(usize::MAX) + reassigned + deleted)
}

/// `FixIncorrectOwnerIdRelationships` step 3: extras whose owner is gone are
/// re-attached by directory, else left unowned. Returns how many were updated.
async fn reattach_orphaned_extras(
    tx: &mut sql::Conn<'_>,
    video: &str,
    movie: &str,
) -> Result<usize, ServiceError> {
    let orphans: Vec<(String, Option<String>)> = sql::query_as(
        r#"SELECT "Id", "Path" FROM "BaseItems"
           WHERE "ExtraType" IS NOT NULL AND "ExtraType" <> 0 AND "OwnerId" IS NOT NULL
             AND "OwnerId" NOT IN (SELECT "Id" FROM "BaseItems")"#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    // The new owner is the lowest-Id video or movie whose path starts with the
    // extra's directory, literally and ignoring case: upstream loads the
    // candidates once and matches `StartsWith(dir, OrdinalIgnoreCase)`. Paths
    // are compared folded by `ordinal_ignore_case_key`.
    if orphans.is_empty() {
        return Ok(0);
    }
    let candidates: Vec<(String, String)> = sql::query_as::<(String, String)>(
        r#"SELECT "Id", "Path" FROM "BaseItems"
           WHERE "Type" IN (?1, ?2) AND "Path" IS NOT NULL ORDER BY "Id""#,
    )
    .bind(video)
    .bind(movie)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?
    .into_iter()
    .map(|(id, path)| (id, ordinal_ignore_case_key(&path)))
    .collect();
    let mut parents: HashMap<String, Option<String>> = HashMap::new();
    let mut reassigned = 0usize;
    for (id, path) in orphans {
        // `string.IsNullOrEmpty(extra.Path)`: left as it is.
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            continue;
        };
        // `Path.GetDirectoryName`; an extra with no directory is left unowned.
        let parent = Path::new(&path)
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned())
            .filter(|dir| !dir.is_empty())
            .and_then(|dir| {
                parents
                    .entry(dir)
                    .or_insert_with_key(|dir| {
                        let prefix = ordinal_ignore_case_key(dir);
                        candidates
                            .iter()
                            .find(|(_, path)| path.starts_with(&prefix))
                            .map(|(id, _)| id.clone())
                    })
                    .clone()
            });
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "Id" = ?1"#)
            .bind(&id)
            .bind(parent)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        reassigned += 1;
    }
    Ok(reassigned)
}

/// `FixIncorrectOwnerIdRelationships` step 1: items sharing a `Path`.
async fn dedupe_paths(tx: &mut sql::Conn<'_>, folder: &str) -> Result<usize, ServiceError> {
    // Step 1: duplicate paths. `(has_children, has_extras, not_folder, created)`
    // sorts the keeper first; the query returns rows newest-first so the
    // last tiebreak is already in order.
    let dups: Vec<(String, String, String, Option<String>)> = sql::query_as(
        r#"SELECT b."Path", b."Id", b."Type", b."DateCreated" FROM "BaseItems" b
           WHERE b."Path" IS NOT NULL
             AND b."Path" IN (SELECT "Path" FROM "BaseItems" WHERE "Path" IS NOT NULL
                              GROUP BY "Path" HAVING COUNT(*) > 1)
           ORDER BY b."Path", b."DateCreated" DESC, b."Id""#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    let mut deleted = 0usize;
    let mut gone: Vec<DeletedRow> = Vec::new();
    let mut by_path: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for (path, id, type_, _) in dups {
        match by_path.last_mut() {
            Some((p, rows)) if *p == path => rows.push((id, type_)),
            _ => by_path.push((path, vec![(id, type_)])),
        }
    }
    for (_, rows) in by_path {
        let mut ranked: Vec<(u8, u8, u8, usize, String)> = Vec::new();
        for (index, (id, type_)) in rows.iter().enumerate() {
            let children: i64 =
                sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "ParentId" = ?1"#)
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db_err)?;
            let extras: i64 =
                sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "OwnerId" = ?1"#)
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db_err)?;
            ranked.push((
                u8::from(children > 0),
                u8::from(extras > 0),
                u8::from(*type_ != folder),
                index,
                id.clone(),
            ));
        }
        // Highest flags win; equal flags → lowest index (newest DateCreated).
        ranked.sort_by(|a, b| (b.0, b.1, b.2, a.3).cmp(&(a.0, a.1, a.2, b.3)));
        for (_, _, _, _, id) in ranked.iter().skip(1) {
            gone.extend(fold_into(tx, id, &ranked[0].4).await?);
            deleted += 1;
        }
    }
    note_deleted_rows(tx, gone).await?;
    Ok(deleted)
}

/// Deletes the row `id` in favour of `keeper`, the way upstream's step 1
/// drops a duplicate: its user data moves to `keeper`, its descendants'
/// user data is detached, its version links go and the extras it owns are
/// left unowned. Returns the rows deleted (`id` and its descendants), for
/// the caller to note ([`note_deleted_rows`]).
async fn fold_into(
    tx: &mut sql::Conn<'_>,
    id: &str,
    keeper: &str,
) -> Result<Vec<DeletedRow>, ServiceError> {
    move_user_data(tx, id, keeper).await?;
    // ParentId cascades may reach children even though the repair keeps
    // owned extras by clearing OwnerId below.
    let gone: Vec<DeletedRow> = sql::query_as::<(String, Option<String>, bool, Option<String>)>(
        r#"WITH RECURSIVE gone("Id") AS (
            SELECT "Id" FROM "BaseItems" WHERE "Id" = ?1
            UNION SELECT b."Id" FROM "BaseItems" b JOIN gone g ON b."ParentId" = g."Id"
        ) SELECT b."Id", b."Path", b."IsFolder", b."Data"
          FROM gone JOIN "BaseItems" b ON b."Id" = gone."Id""#,
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?
    .into_iter()
    .map(|(id, path, is_folder, data)| DeletedRow::new(id, path, is_folder, data))
    .collect();
    let descendants: Vec<String> = gone.iter().map(|row| row.id.clone()).collect();
    detach_user_data(tx, &descendants).await?;

    sql::query(r#"DELETE FROM "LinkedChildren" WHERE "ParentId" = ?1 OR "ChildId" = ?1"#)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = NULL WHERE "OwnerId" = ?1"#)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    Ok(gone)
}

/// The `FerrofinMeta` key listing the rows [`run_all`]'s repairs deleted
/// whose metadata folders and extracted data are still on disk, as a JSON
/// list of [`DeletedRow`]s. The repairs run before the server's directories
/// are loaded, so [`cleanup_deleted_item_data`] removes the folders later in
/// the boot. A row is noted before its delete commits, so a boot that stops
/// in between leaves the work to the next one.
const DELETED_ROWS_KEY: &str = "repair_deleted_rows_v1";

/// A row a repair deleted, as much of it as finding its folders takes: its
/// id and where its media is. Upstream rebuilds each orphaned extra from its
/// `Id`, `Path` and `Type` for the same purpose (`CleanupOrphanedExtras`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DeletedRow {
    id: String,
    path: Option<String>,
    is_folder: bool,
    /// A disc rip's `Data`, which puts its trickplay folder inside its
    /// folder ([`crate::video_versions::containing_folder_path_at`]); `None`
    /// for any other row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
}

impl DeletedRow {
    fn new(id: String, path: Option<String>, is_folder: bool, data: Option<String>) -> Self {
        Self {
            id,
            path,
            is_folder,
            data: data.filter(|data| crate::item_data::is_disc_folder(Some(data))),
        }
    }
}

impl From<BaseItemEntity> for DeletedRow {
    fn from(row: BaseItemEntity) -> Self {
        Self::new(row.id, row.path, row.is_folder, row.data)
    }
}

/// Adds `rows` to [`DELETED_ROWS_KEY`] on `conn`, inside the caller's
/// transaction.
async fn note_deleted_rows(
    conn: &mut sql::Conn<'_>,
    rows: Vec<DeletedRow>,
) -> Result<(), ServiceError> {
    if rows.is_empty() {
        return Ok(());
    }
    let noted: Option<String> =
        sql::query_scalar(r#"SELECT "Value" FROM "FerrofinMeta" WHERE "Key" = ?1"#)
            .bind(DELETED_ROWS_KEY)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
    // An unreadable note never fails the boot: its rows' folders stay.
    let mut all = noted.map_or_else(Vec::new, |noted| {
        parse_deleted_rows(&noted).unwrap_or_else(|err| {
            tracing::warn!(%err, "discarding an unreadable note of rows the repairs deleted");
            Vec::new()
        })
    });
    all.extend(rows);
    let value = serde_json::to_string(&all).map_err(|e| ServiceError::Backend(e.to_string()))?;
    sql::query(
        r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, ?2)
           ON CONFLICT("Key") DO UPDATE SET "Value" = excluded."Value""#,
    )
    .bind(DELETED_ROWS_KEY)
    .bind(value)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// [`DELETED_ROWS_KEY`]'s value, parsed.
fn parse_deleted_rows(value: &str) -> Result<Vec<DeletedRow>, ServiceError> {
    serde_json::from_str(value)
        .map_err(|err| ServiceError::Backend(format!("FerrofinMeta {DELETED_ROWS_KEY}: {err}")))
}

/// Removes what the rows [`run_all`]'s repairs deleted left on disk, as
/// upstream's `LibraryManager.DeleteItemsUnsafeFast` (`LibraryManager.cs:
/// 361-419`) does for the items `CleanupOrphanedExtras` and
/// `FixIncorrectOwnerIdRelationships` delete: each noted row's metadata
/// folders and extracted data ([`ItemDataCleanup`]), then the note
/// (`repair_deleted_rows_v1` in `FerrofinMeta`). Upstream removes them before the rows; here the
/// rows go first, because the repairs run before the configured directories
/// and the extracted-data manager exist. Every row a delete took is
/// cleaned, its descendants included, where upstream cleans the items it
/// was given only, as the scan's removals do here.
///
/// A row whose id is stored again (the previous version saved it during a
/// rolling update) keeps its folders. The trickplay folder beside a row's
/// media stays while a stored row has the same path: a path duplicate's
/// keeper is at that path and the tiles are its own, where upstream's
/// delete takes them. The row's other folders are keyed by its id and go.
///
/// Returns how many rows' folders were removed.
///
/// # Errors
/// Returns [`ServiceError`] if the note or the stored rows cannot be read,
/// or the note cannot be cleared; it stays then, and the next boot tries
/// again.
pub async fn cleanup_deleted_item_data(
    db: &Database,
    cleanup: &ItemDataCleanup,
) -> Result<usize, ServiceError> {
    let Some(value) = db.meta_get(DELETED_ROWS_KEY).await? else {
        return Ok(0);
    };
    let noted = parse_deleted_rows(&value)?;
    let json = |values: Vec<&str>| {
        serde_json::to_string(&values).map_err(|e| ServiceError::Backend(e.to_string()))
    };
    let stored: HashSet<String> = sql::query_scalar(
        r#"SELECT "Id" FROM "BaseItems" WHERE "Id" IN (SELECT "value" FROM json_each(?1))"#,
    )
    .bind(json(noted.iter().map(|row| row.id.as_str()).collect())?)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?
    .into_iter()
    .collect();
    let in_use: HashSet<String> = sql::query_scalar(
        r#"SELECT DISTINCT "Path" FROM "BaseItems"
           WHERE "Path" IN (SELECT "value" FROM json_each(?1))"#,
    )
    .bind(json(
        noted.iter().filter_map(|row| row.path.as_deref()).collect(),
    )?)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?
    .into_iter()
    .collect();
    let mut seen = HashSet::new();
    let rows: Vec<BaseItemEntity> = noted
        .into_iter()
        .filter(|row| !stored.contains(&row.id) && seen.insert(row.id.clone()))
        .map(|row| BaseItemEntity {
            id: row.id,
            path: row.path,
            is_folder: row.is_folder,
            data: row.data,
            ..BaseItemEntity::default()
        })
        .collect();
    let refs: Vec<&BaseItemEntity> = rows.iter().collect();
    cleanup
        .delete_item_data(&refs, &|row: &BaseItemEntity| {
            row.path.as_ref().is_some_and(|path| in_use.contains(path))
        })
        .await;
    sql::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" = ?1"#)
        .bind(DELETED_ROWS_KEY)
        .execute(db.writer())
        .await
        .map_err(db_err)?;
    Ok(rows.len())
}

/// [`cleanup_deleted_item_data`] and its log line, for the composition root.
/// A failure is a warning and never stops the boot: the folders stay, and
/// the next boot tries again. Returns whether it succeeded.
pub async fn run_cleanup_deleted_item_data(db: &Database, cleanup: &ItemDataCleanup) -> bool {
    let result = cleanup_deleted_item_data(db, cleanup).await;
    match &result {
        Ok(0) => {}
        Ok(items) => tracing::info!(
            items,
            "removed the metadata folders and extracted data of items the adoption repairs deleted"
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not remove the folders of items the adoption repairs deleted; \
             the next boot tries again"
        ),
    }
    result.is_ok()
}

/// Reunites the local alternate versions a Ferrofin v1.0.0 scan split off
/// (a Ferrofin-only repair: no Jellyfin release writes this shape). v1.0.0
/// stored an adopted 10.11 version again as a standalone row of its
/// primary's type (the `Movie` id, no owner) beside the 10.11 `Video` row
/// the primary still owns, and emptied the primary's
/// `LocalAlternateVersions`. Left alone, step 1 of
/// [`fix_owner_id_relationships`] keeps whichever row is newer and step 2
/// detaches the survivor, so the version vanishes from its movie until the
/// next scan rebuilds it. Instead the standalone row is kept, the `Video`
/// row folds into it (`fold_into`: both rows' user data survive) and the
/// primary lists the path again, which is the group
/// [`rehome_local_versions`] then completes at boot (owner, pointer, link)
/// and the shape a 12.x scan ends at (`LibraryManager.ResolveAlternateVersion`,
/// `LibraryManager.cs:865-922`). Runs before [`fix_owner_id_relationships`].
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn reunite_split_versions(db: &Database) -> Result<usize, ServiceError> {
    const KEY: &str = "split_versions_v1";
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let video = stored_type_name(BaseItemKind::Video).unwrap_or_default();
    // Reads before it writes: lock first (see `Database::writer`).
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    // (stale video, standalone row, primary, path, primary's path, primary's Data)
    let splits: Vec<(String, String, String, String, String, Option<String>)> = sql::query_as(
        r#"SELECT v."Id", m."Id", p."Id", v."Path", p."Path", p."Data"
           FROM "BaseItems" v
           JOIN "BaseItems" p ON p."Id" = v."OwnerId"
           JOIN "BaseItems" m ON m."Path" = v."Path" AND m."Id" <> v."Id"
           WHERE v."Type" = ?1 AND (v."ExtraType" IS NULL OR v."ExtraType" = 0)
             AND p."Type" <> ?1 AND p."Path" IS NOT NULL AND p."Path" <> v."Path"
             AND (p."ExtraType" IS NULL OR p."ExtraType" = 0)
             AND m."Type" = p."Type" AND m."OwnerId" IS NULL
             AND (m."ExtraType" IS NULL OR m."ExtraType" = 0)
             AND NOT EXISTS (
               SELECT 1 FROM json_each(CASE WHEN json_valid(p."Data") THEN p."Data" ELSE '{}' END,
                                       '$.AdditionalParts') part
               WHERE part."value" = v."Path")
           ORDER BY p."Id", v."Path", m."Id""#,
    )
    .bind(video)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    let mut folded: BTreeSet<String> = BTreeSet::new();
    let mut gone: Vec<DeletedRow> = Vec::new();
    let mut lists: BTreeMap<String, (Option<String>, Vec<String>)> = BTreeMap::new();
    for (stale, standalone, primary, path, primary_path, data) in splits {
        // Two rows of the primary's type at one path: the first (by id) is
        // kept; step 1 of [`fix_owner_id_relationships`] drops the other.
        if !same_folder(&primary_path, &path) || !folded.insert(stale.clone()) {
            continue;
        }
        gone.extend(fold_into(&mut tx, &stale, &standalone).await?);
        lists
            .entry(primary)
            .or_insert_with(|| (data, Vec::new()))
            .1
            .push(path);
    }
    for (primary, (data, paths)) in lists {
        // A primary whose Data is not a JSON object is left as it is: the
        // version is still kept and its history merged, and the scan lists it.
        let mut data: serde_json::Value = match data.as_deref() {
            None => serde_json::json!({}),
            Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
                Ok(value) if value.is_object() => value,
                _ => continue,
            },
        };
        let mut versions = data
            .get("LocalAlternateVersions")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        for path in paths {
            if !versions.iter().any(|v| v.as_str() == Some(path.as_str())) {
                versions.push(serde_json::Value::String(path));
            }
        }
        data["LocalAlternateVersions"] = serde_json::Value::Array(versions);
        sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
            .bind(&primary)
            .bind(data.to_string())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    note_deleted_rows(&mut tx, gone).await?;
    tx.commit().await.map_err(db_err)?;
    done(db, KEY).await?;
    Ok(folded.len())
}

/// Ferrofin modelled a version group by `PrimaryVersionId` alone; 12.0 reads
/// versions from `LinkedChildren`. Write the missing rows for every existing
/// group: local (2) for a version owned by its primary (how upstream's
/// scanner stores one), linked (3) — a merge, wherever the files are —
/// otherwise (`alternate_version_child_type`). Rows already present (an
/// adopted 12.0 database) are left alone.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn backfill_alternate_version_links(db: &Database) -> Result<usize, ServiceError> {
    const KEY: &str = "alternate_version_links_v12";
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let pairs: Vec<(String, String)> = sql::query_as(
        r#"SELECT a."Id", a."PrimaryVersionId" FROM "BaseItems" a
           WHERE a."PrimaryVersionId" IS NOT NULL
             AND a."PrimaryVersionId" IN (SELECT "Id" FROM "BaseItems")
             AND NOT EXISTS (SELECT 1 FROM "LinkedChildren" lc
                             WHERE lc."ParentId" = a."PrimaryVersionId" AND lc."ChildId" = a."Id"
                               AND lc."ChildType" IN (2, 3))
           ORDER BY a."PrimaryVersionId", a."Id""#,
    )
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    // Reads before it writes: lock first (see `Database::writer`).
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let mut written = 0usize;
    for (child, primary) in &pairs {
        let (Ok(child_id), Ok(primary_id)) = (Uuid::parse_str(child), Uuid::parse_str(primary))
        else {
            continue;
        };
        let child_type = alternate_version_child_type(&mut tx, child_id, primary_id).await?;
        append_link(&mut tx, primary, child, child_type).await?;
        written += 1;
    }
    tx.commit().await.map_err(db_err)?;
    done(db, KEY).await?;
    Ok(written)
}

/// The port of 12.1's `RepairAlternateVersionLinks`: `LinkedChildren` rows
/// of type Local(2)/Linked(3) are the truth about version groups, so every
/// child's `PrimaryVersionId` and `PresentationUniqueKey` are re-derived from
/// them. A child linked under a parent that is itself a version follows the
/// chain to the root (a loop keeps its lowest id, .NET `Guid` order, as the
/// primary); a self-link is skipped; a primary that still carries a
/// `PrimaryVersionId` of its own is promoted (`PrimaryVersionId` cleared,
/// key = its own id) unless it is owned, in which case the group stays hidden
/// until `FixIncorrectOwnerIdRelationships` repairs the owner. Runs once per
/// database (`FerrofinMeta`), after [`backfill_alternate_version_links`] has
/// written Ferrofin's own groups into `LinkedChildren`.
///
/// Returns `(repaired children, promoted primaries)`.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn repair_alternate_version_links(db: &Database) -> Result<(usize, usize), ServiceError> {
    const KEY: &str = "alternate_version_links_repaired_v121";
    if !once_on_sqlite(db, KEY).await? {
        return Ok((0, 0));
    }
    let links: Vec<(String, String, i64)> = sql::query_as(
        r#"SELECT "ParentId", "ChildId", "ChildType" FROM "LinkedChildren"
           WHERE "ChildType" IN (2, 3) ORDER BY "ChildId", "ChildType", "ParentId""#,
    )
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    // Local(2) beats Linked(3) for a child under two parents — the ORDER BY
    // puts it first, so the first row per child wins.
    let mut primary_by_child: BTreeMap<Uuid, Uuid> = BTreeMap::new();
    for (parent, child, _) in &links {
        let (Ok(parent), Ok(child)) = (Uuid::parse_str(parent), Uuid::parse_str(child)) else {
            continue;
        };
        primary_by_child.entry(child).or_insert(parent);
    }
    // The loop removes from the map it would otherwise borrow.
    #[allow(clippy::needless_collect)]
    for child in primary_by_child
        .iter()
        .filter(|(child, parent)| child == parent)
        .map(|(child, _)| *child)
        .collect::<Vec<_>>()
    {
        tracing::warn!(child_id = %child, "skipping alternate version linked to itself");
        primary_by_child.remove(&child);
    }
    resolve_primaries(&mut primary_by_child);

    let mut item_ids: Vec<Uuid> = primary_by_child
        .iter()
        .flat_map(|(child, primary)| [*child, *primary])
        .collect();
    item_ids.sort_unstable();
    item_ids.dedup();
    // Reads before it writes: lock first (see `Database::writer`).
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let (mut repaired, mut promoted) = (0usize, 0usize);
    for id in item_ids {
        let Some((primary_version_id, key, owner_id)) =
            sql::query_as::<(Option<String>, Option<String>, Option<String>)>(
                r#"SELECT "PrimaryVersionId", "PresentationUniqueKey", "OwnerId"
                   FROM "BaseItems" WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?
        else {
            continue;
        };
        let stored_primary = primary_version_id
            .as_deref()
            .and_then(|p| Uuid::parse_str(p).ok());
        if let Some(primary) = primary_by_child.get(&id) {
            let expected_key = primary.as_simple().to_string();
            if stored_primary == Some(*primary) && key.as_deref() == Some(expected_key.as_str()) {
                continue;
            }
            set_primary(&mut tx, id, Some(*primary), &expected_key).await?;
            repaired += 1;
        } else if stored_primary.is_some() {
            if owner_id.is_some() {
                tracing::warn!(
                    item_id = %id,
                    owner_id = ?owner_id,
                    "alternate versions are linked to an owned item; the group stays hidden until the owner is repaired"
                );
                continue;
            }
            tracing::warn!(
                item_id = %id,
                stale_primary = ?stored_primary,
                "clearing the stale primary of an item other versions are linked to"
            );
            set_primary(&mut tx, id, None, &id.as_simple().to_string()).await?;
            promoted += 1;
        }
    }
    sql::query(
        r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, '1')
           ON CONFLICT("Key") DO UPDATE SET "Value" = '1'"#,
    )
    .bind(KEY)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok((repaired, promoted))
}

async fn set_primary(
    tx: &mut sql::Conn<'_>,
    id: Uuid,
    primary: Option<Uuid>,
    key: &str,
) -> Result<(), ServiceError> {
    sql::query(
        r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?2, "PresentationUniqueKey" = ?3
           WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(id))
    .bind(primary.map(guid_to_db))
    .bind(key)
    .execute(tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// `RepairAlternateVersionLinks.ResolvePrimaries`: every child maps to the
/// root of its chain; a loop keeps its smallest id (.NET `Guid` order) as the
/// primary and drops that id's own link.
fn resolve_primaries(primary_by_child: &mut BTreeMap<Uuid, Uuid>) {
    let mut resolved: BTreeMap<Uuid, Uuid> = BTreeMap::new();
    // The walk reads the map and removes a loop's primary link, so it cannot
    // borrow the keys it iterates.
    #[allow(clippy::needless_collect)]
    for start in primary_by_child.keys().copied().collect::<Vec<_>>() {
        if resolved.contains_key(&start) {
            continue;
        }
        let mut chain: Vec<Uuid> = Vec::new();
        let mut walked: BTreeSet<Uuid> = BTreeSet::new();
        let mut current = start;
        let primary = loop {
            if let Some(done) = resolved.get(&current) {
                break *done;
            }
            let Some(next) = primary_by_child.get(&current).copied() else {
                break current;
            };
            if !walked.insert(current) {
                let at = chain.iter().position(|c| *c == current).unwrap_or(0);
                let primary = chain[at..]
                    .iter()
                    .copied()
                    .min_by(|a, b| dotnet_guid_cmp(*a, *b))
                    .unwrap_or(current);
                tracing::warn!(
                    loop_ = ?chain[at..],
                    primary_id = %primary,
                    "alternate version links form a loop; keeping the lowest id as the primary"
                );
                primary_by_child.remove(&primary);
                break primary;
            }
            chain.push(current);
            current = next;
        };
        for version in chain {
            resolved.insert(version, primary);
        }
    }
    for (child, primary) in primary_by_child.iter_mut() {
        if let Some(root) = resolved.get(child)
            && root != child
        {
            *primary = *root;
        }
    }
}

/// `System.Guid.CompareTo`: the `int`, `short`, `short` fields as signed
/// numbers, then the eight tail bytes — not the byte order of the string.
fn dotnet_guid_cmp(a: Uuid, b: Uuid) -> std::cmp::Ordering {
    let (a1, a2, a3, a4) = a.as_fields();
    let (b1, b2, b3, b4) = b.as_fields();
    (a1.cast_signed(), a2.cast_signed(), a3.cast_signed(), a4).cmp(&(
        b1.cast_signed(),
        b2.cast_signed(),
        b3.cast_signed(),
        b4,
    ))
}

/// The port of 12.1's `StripEmbeddedLinkedChildren`: `LinkedChildren`,
/// `ExtraIds` and `SupportsExternalTransfer` are dead keys in the serialized
/// `Data` once `LinkedChildren` (the table) is the store, so they are removed
/// from every item that still carries them. Runs once, and after
/// [`import_membership_once`], which is the last reader of that JSON.
///
/// # Errors
/// Returns [`ServiceError`] if the update fails.
pub async fn strip_embedded_linked_children(db: &Database) -> Result<u64, ServiceError> {
    const KEY: &str = "strip_embedded_linked_children_v121";
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let updated = sql::query(
        r#"UPDATE "BaseItems"
           SET "Data" = json_remove("Data", '$.LinkedChildren', '$.ExtraIds', '$.SupportsExternalTransfer')
           WHERE "Data" IS NOT NULL
             AND json_valid("Data") = 1
             AND ("Data" LIKE '%"LinkedChildren"%'
               OR "Data" LIKE '%"ExtraIds"%'
               OR "Data" LIKE '%"SupportsExternalTransfer"%')"#,
    )
    .execute(db.writer())
    .await
    .map_err(db_err)?
    .rows_affected();
    done(db, KEY).await?;
    Ok(updated)
}

/// Ferrofin wrote a merge's version link as `LocalAlternateVersion` (2) when
/// the two files shared a directory; `VideosController.MergeVersions` writes
/// every merge as `LinkedAlternateVersion` (3) — it adds a
/// `LinkedAlternateVersion`, which `ItemPersistenceService.SaveItems` writes
/// as such. A Jellyfin 12.x database does hold type-2 rows — its scanner's
/// local versions, and the Merge Versions plugin's merges, which it stores
/// as owned local versions — and those are kept: a type-2 row stays when its
/// child is owned by the parent (`OwnerId`, no `ExtraType`) or is listed in
/// the parent's `LocalAlternateVersions` (a 10.11 adoption's local versions,
/// which may have no owner: `fix_owner_id_relationships` cleared it on an
/// install adopted before that repair kept it). Every other one is
/// Ferrofin's merge and becomes type 3. Runs once per database, native ones
/// included, after the passes that read version links.
///
/// Returns the number of rows re-typed.
///
/// # Errors
/// Returns [`ServiceError`] if the update fails.
pub async fn retype_merged_version_links(db: &Database) -> Result<u64, ServiceError> {
    const KEY: &str = "merged_version_links_linked_v121";
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let retyped = sql::query(
        r#"UPDATE "LinkedChildren" SET "ChildType" = ?2
           WHERE "ChildType" = ?1
             AND NOT EXISTS (
               SELECT 1 FROM "BaseItems" c
               WHERE c."Id" = "LinkedChildren"."ChildId"
                 AND c."OwnerId" = "LinkedChildren"."ParentId" AND c."ExtraType" IS NULL)
             AND NOT EXISTS (
               SELECT 1 FROM "BaseItems" p, "BaseItems" c,
                    json_each(CASE WHEN json_valid(p."Data") THEN p."Data" ELSE '{}' END,
                              '$.LocalAlternateVersions') v
               WHERE p."Id" = "LinkedChildren"."ParentId"
                 AND c."Id" = "LinkedChildren"."ChildId"
                 AND v."value" = c."Path")"#,
    )
    .bind(LOCAL_ALTERNATE_VERSION)
    .bind(LINKED_ALTERNATE_VERSION)
    .execute(db.writer())
    .await
    .map_err(db_err)?
    .rows_affected();
    done(db, KEY).await?;
    Ok(retyped)
}

/// What [`rehome_local_versions`] changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RehomedVersions {
    /// Rows moved to the id and type of their owner's kind (a local version)
    /// or of `Video` (a stacked part).
    pub rekeyed: usize,
    /// Local alternate versions given their primary's owner, pointer, key,
    /// parent, top parent, folder state, ancestors or version link.
    pub versions: usize,
    /// Stacked parts given their video's owner, parent, top parent, folder
    /// state or ancestors.
    pub parts: usize,
}

/// The kinds whose version groups and stacks the walks plan
/// (`MovieResolver.ResolveVideos`, `MovieResolver.cs:287-317`): a movie,
/// a music video, a plain video, and an episode (`ResolveVideos<Episode>`,
/// `MovieResolver.cs:231-234`).
const GROUPED_KINDS: [BaseItemKind; 4] = [
    BaseItemKind::Movie,
    BaseItemKind::MusicVideo,
    BaseItemKind::Video,
    BaseItemKind::Episode,
];

/// One stored video [`rehome_local_versions`] reads.
#[derive(sqlx::FromRow)]
struct GroupRow {
    #[sqlx(rename = "Id")]
    id: String,
    #[sqlx(rename = "Type")]
    type_: String,
    #[sqlx(rename = "Path")]
    path: Option<String>,
    #[sqlx(rename = "Data")]
    data: Option<String>,
}

/// The data-preserving form of Jellyfin 12.0's version cleanups for a
/// database adopted from 10.11 — `MigrateLinkedChildren.
/// CleanupWrongTypeAlternateVersions` and `CleanupOrphanedAlternateVersionBaseItems`
/// (`Jellyfin.Server/Migrations/Routines/20260113120000_MigrateLinkedChildren.cs:287-350`),
/// which delete 10.11's local alternate versions stored as a plain `Video`
/// and its stacked parts, and the scan that then re-creates them
/// (`LibraryManager.ResolveAlternateVersion`, `LibraryManager.cs:865-922`;
/// `Video.RefreshMetadataForOwnedVideo`, `Video.cs:670-691`). Ferrofin keeps
/// the rows — their user data and streams, and their images and provider
/// ids through the move (a local version then takes its primary's, below) —
/// and gives them the shape the scan would store, so an adopted database's
/// first scan moves nothing for them (owner decision D9c);
/// [`rederive_adopted_versions`] then hands its local versions back to that
/// scan to probe and name as the rows upstream's scan creates:
///
/// - a local version — a row at a path in a movie's, music video's,
///   video's or episode's `LocalAlternateVersions`, or a `ChildType` 2 link's child, in
///   the primary's folder — of another type moves to the id the primary's
///   type derives for its path (the scan's re-key, with what is keyed by its
///   id and its folders; a 10.11 `Video` keeps its refresh stamp, and its
///   provider ids until its primary's copy replaces them — it is the same
///   title, `RekeyKind::Represented`); then
///   it takes the primary as `OwnerId` and `PrimaryVersionId`, the
///   primary's `PresentationUniqueKey` (its N-format id), `ParentId`,
///   `TopParentId`, `IsInMixedFolder` and ancestors, and is linked under it
///   as a local version (`ChildType` 2). Its name stands here: the scan
///   gives it the resolver's once [`rederive_adopted_versions`] handed it
///   back (`library_scan::renamed_extra`).
///
///   Upstream's scan then finds the primary's version links short of its
///   `LocalAlternateVersions` — the deleted row took its link along — and
///   saves the primary (`Video.RefreshedOwnedItems`, `Video.cs:560-575`),
///   whose save gives every local version its images, overview, year,
///   premiere date, community and official rating, genres and provider ids
///   (`Video.UpdateToRepositoryAsync`, `Video.cs:704-726`). So each primary
///   whose version this repair moved, or had to link, gives its versions
///   that copy here ([`ItemPersistenceService::copy_metadata_to_owned_videos`]
///   on `persistence`, which scores the ratings it copies), as the scan
///   does for a version it moves. The moves and links commit before the
///   copy, so the primaries owed one are recorded (`FerrofinMeta`, before a
///   move and with a link) until it is made: a copy that fails, or a boot
///   that stops before it, is made by the next boot.
/// - a stacked part — a row at a path in a video's `AdditionalParts` — of
///   another type moves to its `Video` id as the scan's re-key does
///   (`RekeyKind::Changed`); then it takes the video as `OwnerId`, and the
///   video's `ParentId`, `TopParentId` and ancestors — and its
///   `IsInMixedFolder` when 10.11 stored it without a parent or it was just
///   moved (what upstream's re-created part starts with; a 12.x part keeps
///   the flag it was created with, `Video.cs:690`).
///
/// A row already stored at the new id is folded by the scan's rule
/// (`rekey_source`). Before it changes anything on a file-backed
/// database, the file is copied once to `<db>.pre-rehome` (as a
/// table-rebuilding migration snapshots it). A batch of moves that fails is
/// undone with its folders, its rows left for the scan, and the repair is
/// not marked done, so the next boot tries again.
///
/// It works from the stored state, not from the adoption record, so an
/// install adopted before it existed is repaired too; rows already in the
/// 12.x shape are left alone. Runs once per database (`FerrofinMeta`),
/// after [`run_all`] — it needs the item-id derivation and the folder roots
/// the composition root resolves (`art_root` is the item art root,
/// `{metadata}/library`; `virtual_paths`' `reverse` gives the form a path
/// under it is saved in), and the persistence service the server saves items
/// through (`persistence`, with its localization attached).
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn rehome_local_versions(
    db: &Database,
    derivation: &IdDerivation,
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
    persistence: &dyn ItemPersistenceService,
) -> Result<RehomedVersions, ServiceError> {
    const KEY: &str = ferrofin_db::repair_markers::REHOME_LOCAL_VERSIONS;
    if !once_on_sqlite(db, KEY).await? {
        return Ok(RehomedVersions::default());
    }
    // Primaries an earlier boot moved or linked versions of without copying
    // to them: the copy is still owed.
    let mut copies = pending_copies(db).await?;
    let versions = version_pairs(db).await?;
    let parts = part_pairs(db).await?;
    if !needs_work(db, derivation, &versions, None).await?
        && !needs_work(db, derivation, &parts, Some(BaseItemKind::Video)).await?
    {
        if !copies.is_empty() {
            copy_to_versions(db, persistence, &copies).await?;
            tracing::info!(
                owners = copies.len(),
                "copied primaries' metadata to the local versions an earlier boot re-homed"
            );
        }
        done(db, KEY).await?;
        return Ok(RehomedVersions::default());
    }
    // It rewrites rows users made something of: the file as it was goes
    // aside first, as before a table-rebuilding migration.
    if let Some(backup) = db.snapshot_once(SNAPSHOT_EXTENSION).await? {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before re-homing local versions and stacked parts"
        );
    }
    let folders = FolderRoots {
        virtual_paths,
        art_root,
        path_manager,
    };
    let mut out = RehomedVersions::default();
    // The primaries whose saves upstream's scan makes. One whose version is
    // about to move is owed its copy from before the move commits, so a
    // boot that stops between the move and the copy makes it on the next.
    let owed = copies.len();
    for pair in &versions {
        if rekey_target(derivation, pair, None).is_some() {
            copies.insert(uuid_of(&pair.owner.id)?);
        }
    }
    if copies.len() != owed {
        db.meta_set(COPY_KEY, &encode_copies(&copies)).await?;
    }
    // Local versions first: a version's own stack is owned by its new id.
    let (versions, rekeyed, versions_moved) =
        rekey_to_owner_kind(db, derivation, &folders, versions, None).await?;
    out.rekeyed += rekeyed;
    out.versions = place_owned(db, &versions, Some(&mut copies)).await?;
    copy_to_versions(db, persistence, &copies).await?;
    let parts = part_pairs(db).await?;
    let (parts, rekeyed, parts_moved) =
        rekey_to_owner_kind(db, derivation, &folders, parts, Some(BaseItemKind::Video)).await?;
    out.rekeyed += rekeyed;
    out.parts = place_owned(db, &parts, None).await?;
    // A failed move leaves its row for the scan; the repair runs again on
    // the next boot.
    if versions_moved && parts_moved {
        done(db, KEY).await?;
    }
    Ok(out)
}

/// The `FerrofinMeta` key holding the primaries [`rehome_local_versions`]
/// owes a copy to their local versions (comma-separated ids). The moves and
/// links the copy follows commit before it, so it stays until the copy is
/// made.
const COPY_KEY: &str = "rehome_local_versions_v12_copies";

/// The primaries an earlier [`rehome_local_versions`] still owes a copy
/// ([`COPY_KEY`]).
async fn pending_copies(db: &Database) -> Result<BTreeSet<Uuid>, ServiceError> {
    let Some(value) = db.meta_get(COPY_KEY).await? else {
        return Ok(BTreeSet::new());
    };
    value
        .split(',')
        .filter(|id| !id.is_empty())
        .map(|id| {
            Uuid::parse_str(id).map_err(|err| {
                ServiceError::Backend(format!("FerrofinMeta {COPY_KEY} holds {id:?}: {err}"))
            })
        })
        .collect()
}

/// `owners` as [`COPY_KEY`] stores them.
fn encode_copies(owners: &BTreeSet<Uuid>) -> String {
    owners
        .iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Writes `owners` as [`COPY_KEY`] on `conn`, inside its caller's
/// transaction.
async fn store_copies(
    conn: &mut sql::Conn<'_>,
    owners: &BTreeSet<Uuid>,
) -> Result<(), ServiceError> {
    sql::query(
        r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, ?2)
           ON CONFLICT("Key") DO UPDATE SET "Value" = excluded."Value""#,
    )
    .bind(COPY_KEY)
    .bind(encode_copies(owners))
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Gives the local versions of each of `owners` what its save copies to
/// them ([`ItemPersistenceService::copy_metadata_to_owned_videos`]), then
/// clears [`COPY_KEY`]. A copy that fails leaves the key, so the next boot
/// makes it.
async fn copy_to_versions(
    db: &Database,
    persistence: &dyn ItemPersistenceService,
    owners: &BTreeSet<Uuid>,
) -> Result<(), ServiceError> {
    if owners.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = owners.iter().copied().collect();
    persistence
        .copy_metadata_to_owned_videos(&ids, true, false)
        .await?;
    sql::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" = ?1"#)
        .bind(COPY_KEY)
        .execute(db.writer())
        .await
        .map_err(db_err)?;
    Ok(())
}

/// A stored id, parsed.
fn uuid_of(id: &str) -> Result<Uuid, ServiceError> {
    Uuid::parse_str(id).map_err(|err| ServiceError::Backend(err.to_string()))
}

/// Hands every local alternate version of a database adopted from Jellyfin
/// 10.11 back to the scan, to be derived afresh with its id, user data and
/// links kept (owner decision on gl-1599). Jellyfin 12.x deletes a 10.11
/// local version stored as a `Video` (`MigrateLinkedChildren.
/// CleanupWrongTypeAlternateVersions`) and its scan creates it again
/// (`LibraryManager.ResolveAlternateVersion`, `Video.RefreshMetadataForVersions`,
/// `Video.cs:578-627`): the resolver names it, and its first refresh probes
/// the file, so its `TotalBitrate` and streams are its own where 10.11 had
/// stored the primary's bitrate and its own probe's zeros.
/// [`rehome_local_versions`] keeps the row instead (D9c), so this clears its
/// refresh stamp: the next scan refreshes it as that new row, probe and
/// remote providers included, and gives it the resolver's name in place of
/// the file name 10.11 gave it, unless the item or its name is locked or the
/// name was edited (`library_scan::adopted_version_name`).
///
/// Upstream re-creates only the versions whose type is not their primary's
/// (`ChildType != ParentType`), and 10.11 stored every local version as a
/// `Video` (`GetLocalAlternateVersionIds`, 10.11.8 `Video.cs:367-370`): so
/// the versions handed back are those linked as a local one (`ChildType` 2)
/// under a primary that is not a `Video`. A home video's versions keep their
/// row as upstream keeps it. The ones a scan created since the adoption are
/// handed back too, and so is a version 10.11 already stored with its
/// primary's type (the Merge Versions plugin links movies of other folders
/// as local versions): one more probe and first refresh each, the price of
/// re-deriving a database an earlier Ferrofin adopted and repaired, whose
/// versions all have their primary's type by now.
/// It runs once per database adopted from 10.11 ([`adopted_from_10_11`]),
/// after [`rehome_local_versions`] has completed (until then its versions
/// are not all linked yet); the stamp a scan of the version beside this one
/// in a rolling update writes after it stands. Returns the number of
/// versions handed back.
///
/// # Errors
/// Returns [`ServiceError`] if a query fails; the repair is not marked done
/// then, and the next boot runs it again.
pub async fn rederive_adopted_versions(db: &Database) -> Result<u64, ServiceError> {
    const KEY: &str = ferrofin_db::repair_markers::REDERIVE_ADOPTED_VERSIONS;
    const REHOME_KEY: &str = ferrofin_db::repair_markers::REHOME_LOCAL_VERSIONS;
    if once(db, REHOME_KEY).await? || !once(db, KEY).await? || !adopted_from_10_11(db).await? {
        return Ok(0);
    }
    let handed_back = sql::query(
        r#"UPDATE "BaseItems" SET "DateLastRefreshed" = NULL
           WHERE "DateLastRefreshed" IS NOT NULL
             AND "Id" IN (SELECT link."ChildId" FROM "LinkedChildren" AS link
                          JOIN "BaseItems" AS primary_item ON primary_item."Id" = link."ParentId"
                          WHERE link."ChildType" = ?1 AND primary_item."Type" IS NOT ?2)"#,
    )
    .bind(LOCAL_ALTERNATE_VERSION)
    .bind(stored_type_name(BaseItemKind::Video))
    .execute(db.writer())
    .await
    .map_err(db_err)?
    .rows_affected();
    done(db, KEY).await?;
    Ok(handed_back)
}

/// Whether the database was adopted from Jellyfin 10.11, so Jellyfin 12.0's
/// `MigrateLinkedChildren` (whose `CleanupWrongTypeAlternateVersions` has the
/// versions re-created) never ran on it: its adoption record names a 10.11
/// release, or, adopted by a Ferrofin before 1.2 that wrote no record, its
/// Jellyfin history, which adoption leaves untouched, lacks the routine. A
/// Ferrofin-native database has neither, nor has one on PostgreSQL.
async fn adopted_from_10_11(db: &Database) -> Result<bool, ServiceError> {
    if db.backend() == Backend::Postgres {
        return Ok(false);
    }
    if let Some(adoption) = db.adoption_state().await? {
        return Ok(adoption.generation.starts_with("10.11."));
    }
    let jellyfin: Option<i64> = sql::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '__EFMigrationsHistory'",
    )
    .fetch_optional(db.pool())
    .await
    .map_err(db_err)?;
    Ok(jellyfin.is_some()
        && !db
            .jellyfin_migration_applied("20260113120000_MigrateLinkedChildren")
            .await?)
}

/// [`rehome_local_versions`], then [`rederive_adopted_versions`], and their
/// log lines, for the composition root.
///
/// # Errors
/// Returns [`ServiceError`] if a repair's queries fail.
pub async fn run_rehome_local_versions(
    db: &Database,
    derivation: &IdDerivation,
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
    persistence: &dyn ItemPersistenceService,
) -> Result<(), ServiceError> {
    let rehomed = rehome_local_versions(
        db,
        derivation,
        virtual_paths,
        art_root,
        path_manager,
        persistence,
    )
    .await?;
    if rehomed != RehomedVersions::default() {
        tracing::info!(
            rekeyed = rehomed.rekeyed,
            versions = rehomed.versions,
            parts = rehomed.parts,
            "gave local alternate versions and stacked parts their owner's shape"
        );
    }
    let handed_back = rederive_adopted_versions(db).await?;
    if handed_back > 0 {
        tracing::info!(
            items = handed_back,
            "repaired adopted local alternate versions: the next scan probes and names them afresh"
        );
    }
    Ok(())
}

/// The extension of the database snapshot [`rekey_virtual_seasons`] takes
/// (`jellyfin.db.pre-season-ids`).
const SEASON_SNAPSHOT_EXTENSION: &str = "db.pre-season-ids";

/// Moves every season with no folder of its own that an older Ferrofin scan
/// keyed by the synthetic path `{series folder}/#virtual-season-{n}`
/// ([`legacy_virtual_season_id`]) to the id Jellyfin keys it by — its
/// series, number and name ([`virtual_season_id`],
/// `SeriesMetadataService.CreateSeasonAsync`, `SeriesMetadataService.cs:
/// 449-453`), which the scan now plans for it. The scan's re-key moves it
/// (`rekey_rows`): its user data, images, provider ids and locked fields,
/// its episodes' `ParentId` and `SeasonId`, the ancestors naming it and the
/// Intro Skipper's season state follow, and so do its folders named after
/// the id (`move_item_folders`). Only its id changes, not what it is
/// (`RekeyKind::Represented`: its refresh stamp stays).
///
/// A season stored under any other id — Jellyfin's own, whatever name it
/// was created with — is left alone, as is one whose new id is already
/// stored; the scan keeps a series' stored season of a number either way
/// (`LibraryScanner::reuse_stored_season_ids`). Runs once; a move that
/// fails is undone and the repair runs again on the next boot.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn rekey_virtual_seasons(
    db: &Database,
    derivation: &IdDerivation,
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
) -> Result<usize, ServiceError> {
    const KEY: &str = VIRTUAL_SEASON_IDS_KEY;
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let season_type = stored_type_name(BaseItemKind::Season).unwrap_or_default();
    let rows: Vec<(String, String, Option<i64>, String)> = sql::query_as(
        r#"SELECT s."Id", s."ParentId", s."IndexNumber", p."Path"
           FROM "BaseItems" s JOIN "BaseItems" p ON p."Id" = s."ParentId"
           WHERE s."Type" = ?1 AND s."Path" IS NULL AND p."Path" IS NOT NULL"#,
    )
    .bind(season_type)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    let mut targets: Vec<(Uuid, Uuid)> = Vec::new();
    for (id, series, number, series_path) in rows {
        let (Ok(from), Ok(series_id)) = (Uuid::parse_str(&id), Uuid::parse_str(&series)) else {
            continue;
        };
        if legacy_virtual_season_id(derivation, &series_path, number) != Some(from) {
            continue;
        }
        let Ok(number) = number.map(i32::try_from).transpose() else {
            continue;
        };
        // The name the older scan created it with: `en-US`'s, whatever the
        // library's season-zero name or the server's culture.
        let name = SeasonNames::default().virtual_season(number);
        let Some(to) = virtual_season_id(derivation, series_id, number, &name) else {
            continue;
        };
        if to != from && !stored(db, to).await? {
            targets.push((from, to));
        }
    }
    if targets.is_empty() {
        done(db, KEY).await?;
        return Ok(0);
    }
    // It rewrites rows users made something of: the file as it was goes
    // aside first, as before a table-rebuilding migration.
    if let Some(backup) = db.snapshot_once(SEASON_SNAPSHOT_EXTENSION).await? {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before re-keying seasons with no folder"
        );
    }
    let mut moves: Vec<ItemRekey> = Vec::with_capacity(targets.len());
    let mut renamed: Vec<(Uuid, MovedFolders)> = Vec::with_capacity(targets.len());
    for (from, to) in targets {
        // A season with no folder has no media path (its trickplay folder,
        // which one never has, is the internal one).
        let (folders, dirs) =
            move_item_folders(virtual_paths, art_root, path_manager, (from, to), "", false);
        renamed.push((to, folders));
        moves.push(ItemRekey {
            from,
            to,
            type_name: season_type.to_owned(),
            dirs,
            merged: Vec::new(),
            extra: false,
        });
    }
    let made: BTreeSet<Uuid> = match rekey_rows(db, &moves, RekeyKind::Represented).await {
        Ok(done) => done.iter().map(|m| m.to).collect(),
        Err(err) => {
            tracing::warn!(
                %err,
                "could not re-key seasons with no folder; they keep their ids, \
                 and the repair runs again on the next boot"
            );
            BTreeSet::new()
        }
    };
    for (to, folders) in renamed {
        if made.contains(&to) {
            folders.commit();
        } else {
            folders.undo();
        }
    }
    if made.len() == moves.len() {
        done(db, KEY).await?;
    }
    Ok(made.len())
}

/// The `FerrofinMeta` key of [`rekey_virtual_seasons`].
const VIRTUAL_SEASON_IDS_KEY: &str = "virtual_season_ids_v12";

/// [`rekey_virtual_seasons`] and its log line, for the composition root.
/// Returns whether it finished: `false` when it stopped short (it warned),
/// and the next boot runs it again.
///
/// # Errors
/// Returns [`ServiceError`] if the repair's queries fail.
pub async fn run_rekey_virtual_seasons(
    db: &Database,
    derivation: &IdDerivation,
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
) -> Result<bool, ServiceError> {
    let moved =
        rekey_virtual_seasons(db, derivation, virtual_paths, art_root, path_manager).await?;
    if moved > 0 {
        tracing::info!(
            items = moved,
            "re-keyed seasons with no folder to their series, number and name"
        );
    }
    finished(db, VIRTUAL_SEASON_IDS_KEY).await
}

/// The extension of the database snapshot [`rekey_pathless_playlists`]
/// takes (`jellyfin.db.pre-playlist-folders`).
const PLAYLIST_SNAPSHOT_EXTENSION: &str = "db.pre-playlist-folders";

/// Gives each playlist an older Ferrofin created with no folder the one
/// `PlaylistManager.CreatePlaylist` makes in `playlists`, and moves it to
/// the id `Folder.AddChild` derives from that path
/// (`crate::collection_manager::new_playlist_folder_and_id`, gl-597).
///
/// Jellyfin's rescan resolves every folder in the playlists folder to that
/// id and deletes a playlist row it finds no folder for
/// (`Folder.ValidateChildrenInternal`), so the path and the new id are
/// written together, in the move's own savepoint (`rekey_rows_at`). The path
/// is stored as a create stores it, through `virtual_paths`
/// (`%AppDataPath%/playlists/<name>`, `ReverseVirtualPath`). The
/// entries, owner and shares, user data and images move with it. An upload
/// an older Ferrofin stored in the playlist's metadata folder stays there:
/// nothing tells it from a generated image.
///
/// Playlists are taken in the order they were stored, so of two with one
/// name the older gets the plain folder. Runs once; a move that fails is
/// undone (its folder removed) and the repair runs again on the next boot.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn rekey_pathless_playlists(
    db: &Database,
    derivation: &IdDerivation,
    playlists: &str,
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
) -> Result<usize, ServiceError> {
    const KEY: &str = PLAYLIST_FOLDERS_KEY;
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let playlist_type = stored_type_name(BaseItemKind::Playlist).unwrap_or_default();
    let rows: Vec<(String, Option<String>)> = sql::query_as(
        r#"SELECT "Id", "Name" FROM "BaseItems"
           WHERE "Type" = ?1 AND ("Path" IS NULL OR "Path" = '')
           ORDER BY rowid"#,
    )
    .bind(playlist_type)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    if rows.is_empty() {
        done(db, KEY).await?;
        return Ok(0);
    }
    // It rewrites rows users made something of: the file as it was goes
    // aside first, as before a table-rebuilding migration.
    if let Some(backup) = db.snapshot_once(PLAYLIST_SNAPSHOT_EXTENSION).await? {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before giving playlists their folders"
        );
    }
    let mut complete = true;
    let (mut moves, mut paths, mut renamed) = (Vec::new(), Vec::new(), Vec::new());
    for (id, name) in rows {
        let Ok(from) = Uuid::parse_str(&id) else {
            continue;
        };
        let (path, to) = match crate::collection_manager::new_playlist_folder_and_id(
            db,
            derivation,
            playlists,
            name.as_deref().unwrap_or_default(),
        )
        .await
        {
            Ok(target) => target,
            Err(err) => {
                tracing::warn!(
                    %err,
                    item_id = %from,
                    "could not make a playlist's folder; it keeps its id, \
                     and the repair runs again on the next boot"
                );
                complete = false;
                continue;
            }
        };
        let (folders, dirs) =
            move_item_folders(virtual_paths, art_root, path_manager, (from, to), "", false);
        renamed.push((to, folders, path.clone()));
        moves.push(ItemRekey {
            from,
            to,
            type_name: playlist_type.to_owned(),
            dirs,
            merged: Vec::new(),
            extra: false,
        });
        // Stored as `CreatePlaylist`'s save stores it: `%AppDataPath%/playlists/<name>`.
        paths.push(virtual_paths.reverse(&path));
    }
    let made: BTreeSet<Uuid> = match rekey_rows_at(db, &moves, &paths, RekeyKind::Represented).await
    {
        Ok(done) => done.iter().map(|m| m.to).collect(),
        Err(err) => {
            tracing::warn!(
                %err,
                "could not give playlists their folders; they keep their ids, \
                 and the repair runs again on the next boot"
            );
            BTreeSet::new()
        }
    };
    for (to, folders, path) in renamed {
        if made.contains(&to) {
            folders.commit();
        } else {
            folders.undo();
            if let Err(err) = tokio::fs::remove_dir(&path).await {
                tracing::warn!(%err, path = %path, "could not remove an unused playlist folder");
            }
        }
    }
    if complete && made.len() == moves.len() {
        done(db, KEY).await?;
    }
    Ok(made.len())
}

/// The `FerrofinMeta` key of [`rekey_pathless_playlists`].
const PLAYLIST_FOLDERS_KEY: &str = "playlist_folders_v1";

/// [`rekey_pathless_playlists`] and its log line, for the composition root.
/// Returns whether it finished: `false` when it stopped short (it warned),
/// and the next boot runs it again.
///
/// # Errors
/// Returns [`ServiceError`] if the repair's queries fail.
pub async fn run_rekey_pathless_playlists(
    db: &Database,
    derivation: &IdDerivation,
    playlists: &str,
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
) -> Result<bool, ServiceError> {
    let moved = rekey_pathless_playlists(
        db,
        derivation,
        playlists,
        virtual_paths,
        art_root,
        path_manager,
    )
    .await?;
    if moved > 0 {
        tracing::info!(
            items = moved,
            "gave playlists with no folder their folders and the ids Jellyfin keys them by"
        );
    }
    finished(db, PLAYLIST_FOLDERS_KEY).await
}

/// Moves per transaction in [`rekey_by_name_rows`], keeping each write short.
const BY_NAME_MOVES_PER_TRANSACTION: usize = 128;

/// The moves [`rekey_by_name_rows`] makes: `(from, to, stored type name)`
/// for each row provably Ferrofin's whose derived id is free.
async fn plan_by_name_moves(
    db: &Database,
    identity: &ByNameIdentity,
) -> Result<Vec<(Uuid, Uuid, &'static str)>, ServiceError> {
    let mut planned: Vec<(Uuid, Uuid, &'static str)> = Vec::new();
    let mut kept = 0_usize;
    for (kind, value_type) in [
        (BaseItemKind::Genre, Some(2)),
        (BaseItemKind::Studio, Some(3)),
        (BaseItemKind::MusicGenre, None),
    ] {
        let Some(type_name) = stored_type_name(kind) else {
            continue;
        };
        // A genre or studio is Ferrofin's when its id is its value's
        // `ItemValueId`; a music genre has no value row of its own.
        let rows: Vec<(String, Option<String>, bool)> = match value_type {
            Some(value_type) => sql::query_as(
                r#"SELECT b."Id", b."Name",
                          EXISTS (SELECT 1 FROM "ItemValues" v
                                  WHERE v."ItemValueId" = b."Id" AND v."Type" = ?2)
                   FROM "BaseItems" b WHERE b."Type" = ?1 ORDER BY b.rowid"#,
            )
            .bind(type_name)
            .bind(value_type),
            None => sql::query_as(
                r#"SELECT "Id", "Name", 0 FROM "BaseItems" WHERE "Type" = ?1 ORDER BY rowid"#,
            )
            .bind(type_name),
        }
        .fetch_all(db.pool())
        .await
        .map_err(db_err)?;
        let stored: HashSet<Uuid> = rows
            .iter()
            .filter_map(|(id, ..)| Uuid::parse_str(id).ok())
            .collect();
        let mut targets = HashSet::new();
        for (id, name, is_value_id) in &rows {
            let (Ok(from), Some(name)) = (Uuid::parse_str(id), name.as_deref()) else {
                continue;
            };
            // A music genre is Ferrofin's when its id derives from the bare
            // name, untrimmed (`music_genre_row`) or trimmed
            // (`ensure_by_name_item`).
            let ferrofin_wrote_it = *is_value_id
                || (value_type.is_none()
                    && [name, name.trim()].iter().any(|n| {
                        crate::item_type_lookup::derive_item_id(BaseItemKind::MusicGenre, n)
                            == Some(from)
                    }));
            let Some(to) = identity
                .id(kind, name)
                .filter(|to| ferrofin_wrote_it && *to != from)
            else {
                continue;
            };
            if stored.contains(&to) || !targets.insert(to) {
                tracing::debug!(
                    item_id = %from,
                    to = %to,
                    "a by-name row's derived id is taken; it keeps its id"
                );
                kept += 1;
                continue;
            }
            planned.push((from, to, type_name));
        }
    }
    if kept > 0 {
        tracing::info!(
            kept,
            "genre, music genre or studio rows keep their old ids: another row holds their \
             derived ids"
        );
    }
    Ok(planned)
}

/// Moves the by-name `Genre`, `MusicGenre` and `Studio` rows an earlier
/// Ferrofin wrote under its own ids to the ids Jellyfin derives from their
/// metadata paths (gl-1597, [`ByNameIdentity`]), with their user data, images,
/// provider ids and id-named folders, as a scan's rekey moves an item
/// (`rekey_rows`, `RekeyKind::Represented`: the kind, refresh stamp and
/// provider ids stay).
///
/// Only rows provably Ferrofin's move: a genre or studio whose id is its
/// `ItemValues` row's, and a music genre whose id derives from the bare name
/// (`derive_item_id`). A row under any other id, Jellyfin's on an adopted
/// database among them, stays as it is, and so does a locked row whose value
/// row was pruned and made again under a new id. So does a row whose derived
/// id another row already holds, or that a second row also derives: nothing is
/// folded or deleted.
///
/// It runs on every boot, not once: the previous version, beside this one in
/// a rolling update, keeps writing rows under the old ids, and the next boot
/// moves them. A database with none to move costs one read per kind. A move
/// that fails is undone, its folders with it.
///
/// No snapshot is taken: the moves delete and fold nothing, every reference
/// moves inside the move's transaction under the deferred foreign-key check,
/// and almost every database that ever scanned a genre has rows to move, so
/// a kept copy would cost a full database's disk on nearly every install. The
/// old id stays recoverable: a genre's or studio's is its `ItemValueId`, a
/// music genre's derives from its name.
///
/// ACCEPTED DIVERGENCE (owner decision 2026-11-24, gl-1928): by-name
/// `MusicArtist` rows are left out on purpose. A by-name artist row stored
/// before gl-1624 gave new ones Jellyfin's id keeps the id of its `ItemValues`
/// row where Jellyfin 12.4 would derive one from the name.
/// `LibraryManager.CreateItemByName<MusicArtist>` returns an artist with a
/// matching name before it derives an id, so a database returned to Jellyfin
/// keeps the row, and a move would break saved artist links.
///
/// # Errors
/// Returns [`ServiceError`] if the planning read fails, or a batch's
/// transaction cannot be opened or committed: the repair stops there, the
/// batches made before stay, and the next boot does the rest.
pub async fn rekey_by_name_rows(
    db: &Database,
    identity: &ByNameIdentity,
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
) -> Result<usize, ServiceError> {
    let planned = plan_by_name_moves(db, identity).await?;
    if planned.is_empty() {
        return Ok(0);
    }
    let mut made = 0;
    for chunk in planned.chunks(BY_NAME_MOVES_PER_TRANSACTION) {
        let (mut moves, mut renamed) = (Vec::new(), Vec::new());
        for &(from, to, type_name) in chunk {
            let (folders, dirs) =
                move_item_folders(virtual_paths, art_root, path_manager, (from, to), "", false);
            renamed.push((to, folders));
            moves.push(ItemRekey {
                from,
                to,
                type_name: type_name.to_owned(),
                dirs,
                merged: Vec::new(),
                extra: false,
            });
        }
        let done: BTreeSet<Uuid> = match rekey_rows(db, &moves, RekeyKind::Represented).await {
            Ok(done) => done.iter().map(|m| m.to).collect(),
            // The transaction could not be opened or committed (a move that
            // fails alone is undone inside it): the lock or the database is
            // the problem, and the next batch would wait as long again. Stop
            // here; the batches already made stay, the next boot does the rest.
            Err(err) => {
                for (_, folders) in renamed {
                    folders.undo();
                }
                return Err(err);
            }
        };
        for (to, folders) in renamed {
            if done.contains(&to) {
                folders.commit();
            } else {
                folders.undo();
            }
        }
        made += done.len();
    }
    Ok(made)
}

/// [`rekey_by_name_rows`] and its log line, for the composition root: a
/// failure is logged and the next boot retries, never stopping this one.
/// Returns whether it succeeded (or had nothing to do, as always on PostgreSQL).
pub async fn run_rekey_by_name_rows(
    db: &Database,
    identity: Option<&ByNameIdentity>,
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
) -> bool {
    let Some(identity) = identity.filter(|_| db.backend() == Backend::Sqlite) else {
        return true;
    };
    let result = rekey_by_name_rows(db, identity, virtual_paths, art_root, path_manager).await;
    match &result {
        Ok(0) => {}
        Ok(moved) => tracing::info!(
            moved,
            "moved genre, music genre and studio rows to the ids Jellyfin derives"
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not move genre, music genre and studio rows to their ids; the next boot retries"
        ),
    }
    result.is_ok()
}

/// The extension of the database snapshot [`expand_saved_playlist_containers`]
/// takes (`ferrofin.db.pre-playlist-containers`).
const PLAYLIST_CONTAINERS_SNAPSHOT_EXTENSION: &str = "db.pre-playlist-containers";

/// What [`expand_saved_playlist_containers`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExpandedPlaylists {
    /// Playlists whose container entries were replaced by their contents.
    pub expanded: usize,
    /// Playlists given a media type.
    pub stamped: usize,
    /// Playlists left for the next boot: one failed, one has no folder yet,
    /// or the previous version changed its entries while they were read.
    pub pending: usize,
}

/// Ferrofin before 1.4.0 stored a container a playlist create or add named
/// (an album, artist, genre, season, series, box set or folder) as one entry,
/// and gave a new playlist no media type (gl-6). Jellyfin's
/// `AddToPlaylistInternal` stores the container's tracks or episodes
/// (`Playlist.GetPlaylistItems`) and `CreatePlaylist` always stores a media
/// type, so a client queueing such a playlist got an album as one track, and
/// a `MediaTypes` filter dropped the playlist. This brings each playlist to
/// what a create or add stores today (the playlist manager's
/// `saved_container_plan`): each container entry
/// replaced in place by its contents as the playlist's owner sees them, and
/// the media type the entries give.
///
/// Only a playlist a create made is changed, one in the playlists folder: a
/// playlist the scan found in a library takes its entries and media type
/// from its file or folder. A playlist with no folder yet waits for
/// [`rekey_pathless_playlists`], which runs first, to give it one. Entry ids
/// (the items' ids) and the positions after an expanded entry change, so the
/// file is snapshotted first. Runs once; a playlist that failed, or that the
/// previous version changed while it was read, keeps its entries, and the
/// repair runs again on the next boot.
///
/// # Errors
/// Returns [`ServiceError`] if the playlists cannot be listed, the snapshot
/// cannot be written (nothing is changed then) or the marker write fails.
pub async fn expand_saved_playlist_containers(
    db: &Database,
    playlists: &crate::FerrofinPlaylistManager,
) -> Result<ExpandedPlaylists, ServiceError> {
    const KEY: &str = "playlist_containers_expanded_v1";
    let mut result = ExpandedPlaylists::default();
    if !once_on_sqlite(db, KEY).await? {
        return Ok(result);
    }
    let rows: Vec<(String, Option<String>, Option<String>)> = sql::query_as(
        r#"SELECT p."Id", p."Path", fp."OwnerUserId" FROM "BaseItems" p
           LEFT JOIN "FerrofinPlaylists" fp ON fp."PlaylistId" = p."Id"
           WHERE p."Type" = ?1 ORDER BY p.rowid"#,
    )
    .bind(stored_type_name(BaseItemKind::Playlist).unwrap_or_default())
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    let mut plans = Vec::new();
    for (id, path, owner) in rows {
        let Ok(id) = Uuid::parse_str(&id) else {
            continue;
        };
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            result.pending += 1;
            continue;
        };
        if !playlists.in_playlists_folder(&path) {
            continue;
        }
        let owner = owner
            .as_deref()
            .and_then(|owner| Uuid::parse_str(owner).ok())
            .unwrap_or_else(Uuid::nil);
        match playlists.saved_container_plan(id, owner).await {
            Ok(Some(plan)) => plans.push(plan),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    %err,
                    item_id = %id,
                    "could not read a playlist an older Ferrofin saved; \
                     the repair runs again on the next boot"
                );
                result.pending += 1;
            }
        }
    }
    if !plans.is_empty()
        && let Some(backup) = db
            .snapshot_once(PLAYLIST_CONTAINERS_SNAPSHOT_EXTENSION)
            .await?
    {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before expanding playlist container entries"
        );
    }
    for plan in &plans {
        match playlists.apply_saved_container_plan(plan).await {
            Ok(true) => {
                result.expanded += usize::from(plan.expands());
                result.stamped += usize::from(plan.stamps());
            }
            Ok(false) => {
                tracing::debug!(
                    item_id = %plan.playlist(),
                    "a playlist changed while its container entries were read; \
                     the repair runs again on the next boot"
                );
                result.pending += 1;
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    item_id = %plan.playlist(),
                    "could not expand a playlist's container entries; \
                     the repair runs again on the next boot"
                );
                result.pending += 1;
            }
        }
    }
    if result.pending == 0 {
        done(db, KEY).await?;
    }
    Ok(result)
}

/// [`expand_saved_playlist_containers`] and its log line, for the
/// composition root. A failure is logged, not returned: the repair is not
/// needed to serve, and it runs again on the next boot. Returns whether it
/// succeeded with no playlist left for the next boot.
pub async fn run_expand_saved_playlist_containers(
    db: &Database,
    playlists: &crate::FerrofinPlaylistManager,
) -> bool {
    let result = expand_saved_playlist_containers(db, playlists).await;
    match &result {
        Ok(ExpandedPlaylists {
            expanded: 0,
            stamped: 0,
            pending: 0,
        }) => {}
        Ok(did) => tracing::info!(
            expanded = did.expanded,
            stamped = did.stamped,
            pending = did.pending,
            "brought playlists an older Ferrofin saved to what a create or add stores: \
             container entries expanded, media types stamped"
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not expand the container entries of playlists an older Ferrofin saved; \
             the repair runs again on the next boot"
        ),
    }
    result.is_ok_and(|did| did.pending == 0)
}

/// What [`save_playlist_xml_once`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedPlaylistXml {
    /// Files written.
    pub written: usize,
    /// Playlists whose file could not be written; the repair runs again on
    /// the next boot.
    pub pending: usize,
    /// The first of those failures, for the one warning.
    pub first_error: Option<String>,
}

/// Writes the `playlist.xml` of every playlist in the playlists folder once,
/// from what the database holds (gl-341). No earlier Ferrofin wrote the file:
/// a playlist Jellyfin made keeps the file Jellyfin last wrote, whatever was
/// changed here since, and a refresh now reads that file (a full refresh
/// merges its shares into the stored ones), so a share removed, or a name or
/// lock changed, since adoption would come back from it. A playlist the saver
/// does not write (a server-wide disable list) is left alone. When a file
/// cannot be written, the repair runs again on the next boot, and then writes
/// every playlist's file again.
///
/// During a rolling update the previous version keeps serving after this
/// ran: a change it makes to a playlist is not in that playlist's file until
/// the playlist is next changed here, and until then a full refresh of it can
/// take a share the previous version removed back from the file.
///
/// # Errors
/// Returns [`ServiceError`] if the playlists cannot be listed or the marker
/// write fails.
pub async fn save_playlist_xml_once(
    db: &Database,
    playlists: &crate::FerrofinPlaylistManager,
    saver: &ferrofin_providers::container_xml::ContainerXmlSaver,
    persistence: &dyn ItemPersistenceService,
) -> Result<SavedPlaylistXml, ServiceError> {
    const KEY: &str = "playlist_xml_saved_v1";
    let mut result = SavedPlaylistXml::default();
    if !once_on_sqlite(db, KEY).await? {
        return Ok(result);
    }
    let rows: Vec<(String, Option<String>)> =
        sql::query_as(r#"SELECT "Id", "Path" FROM "BaseItems" WHERE "Type" = ?1 ORDER BY rowid"#)
            .bind(stored_type_name(BaseItemKind::Playlist).unwrap_or_default())
            .fetch_all(db.pool())
            .await
            .map_err(db_err)?;
    for (id, path) in rows {
        let (Ok(id), Some(path)) = (Uuid::parse_str(&id), path) else {
            continue;
        };
        if !playlists.in_playlists_folder(&path) {
            continue;
        }
        // `MetadataEdit`, as a playlist manager change saves it; the stamp
        // after the write keeps the file from reading as changed.
        let outcome = match saver
            .save(id, ferrofin_traits::providers::ItemUpdateType::MetadataEdit)
            .await
        {
            Ok(true) => persistence.touch_item_updated(id).await.map(|_| true),
            other => other,
        };
        match outcome {
            Ok(true) => result.written += 1,
            Ok(false) => {}
            // One line per playlist would scale with the library: the count
            // is the caller's warning.
            Err(err) => {
                tracing::debug!(
                    %err,
                    item_id = %id,
                    path = %path,
                    "could not save a playlist's playlist.xml"
                );
                result.pending += 1;
                result
                    .first_error
                    .get_or_insert_with(|| format!("{path}: {err}"));
            }
        }
    }
    if result.pending == 0 {
        done(db, KEY).await?;
    }
    Ok(result)
}

/// [`save_playlist_xml_once`] and its log line, for the composition root. A
/// failure is logged, not returned: the repair is not needed to serve, and it
/// runs again on the next boot. Returns whether it succeeded with no
/// playlist left for the next boot.
pub async fn run_save_playlist_xml_once(
    db: &Database,
    playlists: &crate::FerrofinPlaylistManager,
    saver: &ferrofin_providers::container_xml::ContainerXmlSaver,
    persistence: &dyn ItemPersistenceService,
) -> bool {
    let result = save_playlist_xml_once(db, playlists, saver, persistence).await;
    match &result {
        Ok(SavedPlaylistXml {
            written: 0,
            pending: 0,
            ..
        }) => {}
        Ok(did) if did.pending > 0 => tracing::warn!(
            written = did.written,
            pending = did.pending,
            first_error = did.first_error.as_deref().unwrap_or_default(),
            "could not save the playlist.xml of some playlists in the playlists folder \
             (each one's reason is logged at debug); the repair runs again on the next boot"
        ),
        Ok(did) => tracing::info!(
            written = did.written,
            "wrote the playlist.xml of the playlists in the playlists folder from the database"
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not write the playlists' playlist.xml; the repair runs again on the next boot"
        ),
    }
    result.is_ok_and(|did| did.pending == 0)
}

/// The extension of the database snapshot
/// [`merge_legacy_collections_library`] takes
/// (`jellyfin.db.pre-collections-library`).
const COLLECTIONS_SNAPSHOT_EXTENSION: &str = "db.pre-collections-library";

/// What [`merge_legacy_collections_library`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedCollectionsLibrary {
    /// The row it retired.
    pub retired: Uuid,
    /// The library that holds the box sets now.
    pub library: Uuid,
    /// The folder they hang off now.
    pub folder: Uuid,
    /// How many items moved.
    pub moved: u64,
}

/// Retires the bare `CollectionFolder` an older Ferrofin stored at
/// `{data}/collections` for the Collections library
/// (`6f929a39…` under the Jellyfin derivation).
///
/// Upstream's library is a real one (`AddVirtualFolder` in
/// `CollectionManager.EnsureLibraryFolder`), and a box set's parent is the
/// plain `Folder` for that directory, a child of the aggregate root
/// (`crate::collections_library`). A database whose row is the old one has
/// no such library, or, where an older build ran on a database adopted from
/// Jellyfin, has both, with the box sets split between them. Either way this
/// leaves one library: the one that lists the directory if there is one (under
/// whatever name, in whatever language), else a new one taking the old row's
/// name; that library's `Folder`; and every box set under it.
///
/// Decided from the rows alone, so it needs no marker and runs again after any
/// step that failed (never on PostgreSQL, which holds no such row). The order
/// keeps each stop usable:
///
/// 1. The database file goes aside once, as before a table-rebuilding migration.
/// 2. The library and its `Folder` are made. The old row still stands, and
///    a box set still finds a parent.
/// 3. Users' preferences (`EnabledFolders`, `BlockedMediaFolders` and the rest)
///    move to the library. They go before the row: the row's presence is what
///    brings this repair back, so a stop here is finished by the next boot,
///    where a row gone first would leave users naming an id nothing retries.
/// 4. In one transaction, what hangs off the old row moves and the row goes
///    (`merge_into_location`).
///
/// # Errors
/// Returns [`ServiceError`] if a step fails. The old row stays, and with it every
/// box set where it was; the next boot starts over.
pub async fn merge_legacy_collections_library(
    db: &Database,
    virtual_folders: &crate::FerrofinVirtualFolderManager,
    derivation: &IdDerivation,
    (data_path, root_folder_path): (&str, &str),
    paths: &VirtualPathExpander,
) -> Result<Option<MergedCollectionsLibrary>, ServiceError> {
    use crate::collections_library::{CollectionsLibrary, parse_id};
    use crate::library_structure_repository::{LocationTarget, merge_into_location};
    if db.backend() == Backend::Postgres {
        return Ok(None);
    }
    let library = CollectionsLibrary::new(
        db.clone(),
        derivation.clone(),
        data_path,
        root_folder_path,
        paths.clone(),
    );
    let Some(legacy) = library.legacy_container().await? else {
        return Ok(None);
    };
    let retired = parse_id(&legacy)?;
    let name = legacy.name.as_deref().unwrap_or("Collections");
    if let Some(backup) = db.snapshot_once(COLLECTIONS_SNAPSHOT_EXTENSION).await? {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before moving the collections library"
        );
    }
    let cannot = |what: &str| ServiceError::backend(format!("no {what} to move box sets to"));
    let target = library.ensure_library(virtual_folders, name).await?;
    let folder = library
        .ensure_folder()
        .await?
        .ok_or_else(|| cannot("folder"))?;
    let aggregate = library.aggregate().ok_or_else(|| cannot("root"))?;
    virtual_folders
        .move_boxsets_preferences((retired, name), (target.id, &target.name))
        .await?;
    let moved = merge_into_location(
        db,
        retired,
        LocationTarget {
            folder: folder.id,
            aggregate,
            library: target.id,
        },
    )
    .await?;
    Ok(Some(MergedCollectionsLibrary {
        retired,
        library: target.id,
        folder: folder.id,
        moved,
    }))
}

/// [`merge_legacy_collections_library`] and its log line, for the composition
/// root. A failure is a warning and never stops the boot: the old row keeps
/// working, as it did before this version, and the next boot tries again.
/// Returns whether it succeeded.
pub async fn run_merge_legacy_collections_library(
    db: &Database,
    virtual_folders: &crate::FerrofinVirtualFolderManager,
    derivation: &IdDerivation,
    directories: (&str, &str),
    paths: &VirtualPathExpander,
) -> bool {
    let result =
        merge_legacy_collections_library(db, virtual_folders, derivation, directories, paths).await;
    match &result {
        Ok(None) => {}
        Ok(Some(merged)) => tracing::info!(
            count = merged.moved,
            item_id = %merged.folder,
            library = %merged.library,
            "moved the box sets of the retired row {} into the collections library",
            merged.retired
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not move the collections library; box sets stay where they are, \
             and the next boot tries again"
        ),
    }
    result.is_ok()
}

/// The `FerrofinMeta` key of [`rekey_pathless_box_sets`].
const BOX_SET_FOLDERS_KEY: &str = "box_set_folders_v1";

/// The extension of the database snapshot [`rekey_pathless_box_sets`]
/// takes (`jellyfin.db.pre-box-set-folders`).
const BOX_SET_SNAPSHOT_EXTENSION: &str = "db.pre-box-set-folders";

/// Gives each box set an older Ferrofin (before 1.4.0) created with no folder
/// the one `CollectionManager.CreateCollectionAsync` makes,
/// `<collections>/<name> [boxset]`, and moves it to the id `Folder.AddChild`
/// derives from that path (`crate::collection_manager::new_box_set_folder_and_id`,
/// gl-738), as [`rekey_pathless_playlists`] does for playlists.
///
/// `<collections>` is where a new box set goes: the Collections library's
/// folder (`CollectionsLibrary::find`, `FindFolders`), else
/// `{data}/collections`. The path is stored as a create stores it
/// (`%AppDataPath%/collections/…`, `ReverseVirtualPath`), together with the
/// new id in the move's own savepoint (`rekey_rows_at`). Its members, the
/// playlists holding it, users' favourites and played state, and its images
/// move with it; a client holding the old id has to look it up again. Its
/// metadata folder is renamed to the new id, and the artwork an older
/// Ferrofin saved there stays in it, not beside the box set. One never
/// refreshed gets a refresh stamp without being refreshed, so the next scan
/// keeps its name.
///
/// Box sets are taken in the order they were stored, one move each, so of two
/// with one name the older gets the plain folder. A box set with a path is
/// never touched. Runs once; a move that fails is undone and the repair runs
/// again on the next boot.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn rekey_pathless_box_sets(
    db: &Database,
    derivation: &IdDerivation,
    (data_path, root_folder_path): (&str, &str),
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
) -> Result<usize, ServiceError> {
    const KEY: &str = BOX_SET_FOLDERS_KEY;
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let box_set_type = stored_type_name(BaseItemKind::BoxSet).unwrap_or_default();
    let rows: Vec<(String, Option<String>)> = sql::query_as(
        r#"SELECT "Id", "Name" FROM "BaseItems"
           WHERE "Type" = ?1 AND ("Path" IS NULL OR "Path" = '')
           ORDER BY rowid"#,
    )
    .bind(box_set_type)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    if rows.is_empty() {
        done(db, KEY).await?;
        return Ok(0);
    }
    if let Some(backup) = db.snapshot_once(BOX_SET_SNAPSHOT_EXTENSION).await? {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before giving box sets their folders"
        );
    }
    let collections = crate::collections_library::CollectionsLibrary::new(
        db.clone(),
        derivation.clone(),
        data_path,
        root_folder_path,
        virtual_paths.clone(),
    )
    .find()
    .await?
    .map_or_else(|| format!("{data_path}/collections"), |folder| folder.path);
    let (mut moved, mut failed, mut first_error) = (0_usize, 0_usize, None);
    for (id, name) in rows {
        let Ok(from) = Uuid::parse_str(&id) else {
            continue;
        };
        // One move at a time: the next name's id is free only once the row
        // before it stands at its own.
        let item = (from, name.as_deref().unwrap_or_default());
        let folders = (art_root, path_manager);
        match give_box_set_its_folder(db, derivation, &collections, virtual_paths, folders, item)
            .await
        {
            Ok(()) => moved += 1,
            Err(err) => {
                tracing::debug!(%err, item_id = %from, "could not give a box set its folder");
                failed += 1;
                first_error.get_or_insert(err);
            }
        }
    }
    match first_error {
        None => done(db, KEY).await?,
        Some(err) => tracing::warn!(
            %err,
            failed,
            "could not give some box sets their folders; they keep their ids, \
             and the repair runs again on the next boot"
        ),
    }
    Ok(moved)
}

/// One [`rekey_pathless_box_sets`] move: box set `from`, named `name`, gets
/// its folder in `collections` and the id that folder derives, or, when the
/// move fails, keeps its id, its folders, and no new folder (only the refresh
/// stamp stays, which only an explicit refresh of that box set reads).
///
/// # Errors
/// The [`ServiceError`] that kept the folder from being made or the row from
/// being moved.
async fn give_box_set_its_folder(
    db: &Database,
    derivation: &IdDerivation,
    collections: &str,
    virtual_paths: &VirtualPathExpander,
    (art_root, path_manager): (Option<&Path>, Option<&dyn PathManager>),
    (from, name): (Uuid, &str),
) -> Result<(), ServiceError> {
    // An older Ferrofin's create queued no refresh, and the scan refreshes a
    // box set only once it has a folder: its first refresh would be the
    // scan's, in `Default` mode, which takes the provider's name over the
    // user's (`MetadataService` `shouldReplace`). Upstream's create with
    // members refreshes it at once in `FullRefresh`, which keeps the name.
    // TODO(gl-1717, open work item): queue that create-time refresh; the
    // stamp only keeps the scan's first refresh from renaming it.
    sql::query(
        r#"UPDATE "BaseItems" SET "DateLastRefreshed" = ?2
           WHERE "Id" = ?1 AND "DateLastRefreshed" IS NULL"#,
    )
    .bind(guid_to_db(from))
    .bind(ferrofin_db::store::datetime_to_db(chrono::Utc::now()))
    .execute(db.writer())
    .await
    .map_err(db_err)?;
    let (path, to) =
        crate::collection_manager::new_box_set_folder_and_id(db, derivation, collections, name)
            .await?;
    let (folders, dirs) =
        move_item_folders(virtual_paths, art_root, path_manager, (from, to), "", false);
    let rekey = ItemRekey {
        from,
        to,
        type_name: stored_type_name(BaseItemKind::BoxSet)
            .unwrap_or_default()
            .to_owned(),
        dirs,
        merged: Vec::new(),
        extra: false,
    };
    let stored = virtual_paths.reverse(&path);
    let moved = rekey_rows_at(db, &[rekey], &[stored], RekeyKind::Represented).await;
    if matches!(&moved, Ok(done) if !done.is_empty()) {
        folders.commit();
        return Ok(());
    }
    folders.undo();
    // A row stored at the id meanwhile (the previous version's create of the
    // same name) owns the folder; when that cannot be read, it is kept.
    let owned = match crate::item_persistence_service::row_exists(db, to).await {
        Ok(owned) => owned,
        Err(err) => {
            tracing::debug!(%err, item_id = %to, "could not look for a row at a box set's new id");
            true
        }
    };
    if !owned && let Err(err) = tokio::fs::remove_dir(&path).await {
        tracing::debug!(%err, path = %path, "could not remove an unused box set folder");
    }
    moved?;
    Err(ServiceError::backend(format!(
        "box set {from} was not moved to {to}"
    )))
}

/// [`rekey_pathless_box_sets`] and its log line, for the composition root. A
/// failure is a warning and never stops the boot: the box sets keep their ids
/// and work as before, and the next boot tries again. Returns whether it
/// finished: `false` after a failure it warned about, here or for some box
/// sets.
pub async fn run_rekey_pathless_box_sets(
    db: &Database,
    derivation: &IdDerivation,
    directories: (&str, &str),
    virtual_paths: &VirtualPathExpander,
    art_root: Option<&Path>,
    path_manager: Option<&dyn PathManager>,
) -> bool {
    let result = rekey_pathless_box_sets(
        db,
        derivation,
        directories,
        virtual_paths,
        art_root,
        path_manager,
    )
    .await;
    match &result {
        Ok(0) => {}
        Ok(moved) => tracing::info!(
            items = moved,
            "gave box sets with no folder their folders and the ids Jellyfin keys them by"
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not give box sets their folders; they keep their ids, \
             and the next boot tries again"
        ),
    }
    result.is_ok() && matches!(finished(db, BOX_SET_FOLDERS_KEY).await, Ok(true))
}

/// The extension of the database snapshot [`sweep_missing_items`] takes
/// (`jellyfin.db.pre-missing-items`).
const SWEEP_SNAPSHOT_EXTENSION: &str = "db.pre-missing-items";

/// How many items [`stale_file_items`] checks between progress lines
/// (upstream's `FileCheckProgressLogStep`): a check on offline storage can
/// block for the mount timeout.
const FILE_CHECK_PROGRESS_STEP: usize = 10_000;

/// How many items [`delete_swept`] deletes between progress lines
/// (upstream's `DeleteProgressLogStep`).
const DELETE_PROGRESS_STEP: usize = 25;

/// What [`sweep_missing_items`] deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweptItems {
    /// Items whose `TopParentId` named no stored item.
    pub deleted_libraries: usize,
    /// Items whose file was gone, or whose path was outside every library
    /// location.
    pub stale: usize,
}

/// Jellyfin 12.0's last two item sweeps, for a database adopted from 10.11
/// (owner decision on gl-521): `MigrateLinkedChildren.
/// CleanupItemsFromDeletedLibraries` and `CleanupStaleFileEntries`
/// (`Jellyfin.Server/Migrations/Routines/20260113120000_MigrateLinkedChildren.cs:353-565`
/// at v12.2), in that order, after the version cleanups
/// [`rehome_local_versions`] ports. Jellyfin runs them once, when it
/// upgrades a 10.11 database; here they run once per database whose
/// adoption record names a 10.11 release, an install whose adoption an
/// earlier Ferrofin recorded included.
///
/// - **Deleted libraries:** every item whose `TopParentId` names no stored
///   item and no library on disk. The library definitions are read first:
///   that listing restores a library's missing `CollectionFolder` row, which
///   an install an earlier Ferrofin adopted can lack while its items name
///   it. Ids are compared parsed, so a `TopParentId` stored in another
///   spelling of a stored id is kept (EF compares the text).
/// - **Stale files:** every non-folder, non-virtual item with a path that,
///   expanded, is not under the internal metadata directory and is under a
///   library location that exists and lists an entry, where no file or
///   folder is at the path. An item outside every location goes too, but
///   only while every location lists an entry, and never one under a library
///   whose definition folder (`{user views}/{name}`) is gone: both look
///   the same as storage that failed to mount. An item under a location that
///   is missing, empty or fails on its first listing is kept. Paths compare
///   as `StartsWith(…, OrdinalIgnoreCase)`. Unlike upstream, whose
///   `File.Exists || Directory.Exists` reads an I/O error as a missing file,
///   an item whose path cannot be checked is kept (owner decision on gl-951,
///   2026-10-27): a transient storage error never removes it.
///
/// Each item goes through the library manager's delete (`LibraryManager.
/// DeleteItem` with `DeleteFileLocation = false`: no media file is touched),
/// which takes its descendants and owned extras, keeps its play state on the
/// placeholder item with a retention date and removes its metadata folders
/// and extracted data. A delete that fails is logged and skipped, as
/// upstream does; so is one the library manager refuses, unlike upstream (it
/// never deletes a root, a library's own folder, a view or a by-name item).
/// Before the first delete, the database file is copied once
/// to `<db>.pre-missing-items`, as before a table-rebuilding migration.
///
/// # Errors
/// Returns [`ServiceError`] if a query fails or the library definitions
/// cannot be read; the sweep is not marked done then, and the next boot
/// runs it again.
pub async fn sweep_missing_items(
    db: &Database,
    library: &dyn LibraryManager,
    virtual_folders: &dyn VirtualFolderManager,
    paths: &VirtualPathExpander,
    internal_metadata: &str,
    user_views: &str,
) -> Result<SweptItems, ServiceError> {
    const KEY: &str = ferrofin_db::repair_markers::MISSING_ITEM_SWEEPS;
    let Some(adoption) = db.adoption_state().await? else {
        return Ok(SweptItems::default());
    };
    if !adoption.generation.starts_with("10.11.") || !once(db, KEY).await? {
        return Ok(SweptItems::default());
    }
    let folders = virtual_folders.get_virtual_folders().await?;
    let orphaned = items_from_deleted_libraries(db, &folders).await?;
    let deleted_libraries =
        delete_swept(db, library, &orphaned, "items from deleted libraries").await?;
    let missing = stale_file_items(db, &folders, paths, internal_metadata, user_views).await?;
    let stale = delete_swept(db, library, &missing, "items with missing files").await?;
    done(db, KEY).await?;
    Ok(SweptItems {
        deleted_libraries,
        stale,
    })
}

/// [`sweep_missing_items`] and its log lines, for the composition root.
///
/// # Errors
/// Returns [`ServiceError`] if the sweep fails.
pub async fn run_sweep_missing_items(
    db: &Database,
    library: &dyn LibraryManager,
    virtual_folders: &dyn VirtualFolderManager,
    paths: &VirtualPathExpander,
    internal_metadata: &str,
    user_views: &str,
) -> Result<(), ServiceError> {
    let swept = sweep_missing_items(
        db,
        library,
        virtual_folders,
        paths,
        internal_metadata,
        user_views,
    )
    .await?;
    if swept.deleted_libraries > 0 {
        tracing::info!(
            items = swept.deleted_libraries,
            "removed items from deleted libraries"
        );
    }
    if swept.stale > 0 {
        tracing::info!(
            items = swept.stale,
            "removed items whose files are gone or outside every library location"
        );
    }
    Ok(())
}

/// The `FerrofinMeta` key of [`remove_orphaned_playlists`].
const ORPHANED_PLAYLIST_OWNERS_KEY: &str = "orphaned_playlist_owners_v1";

/// The extension of the database snapshot [`remove_orphaned_playlists`]
/// takes (`jellyfin.db.pre-orphaned-playlists`).
const ORPHANED_PLAYLISTS_SNAPSHOT_EXTENSION: &str = "db.pre-orphaned-playlists";

/// Disposes of the playlists whose owner has no `Users` row as if that
/// owner's deletion had just run (owner decision on gl-577): `remove_playlists`
/// for each such owner, which hands a playlist shared with users who exist
/// to the first of them with edit rights, else the first of them, and
/// deletes any other unless it is open access.
///
/// Before the fix for gl-131, deleting a user left their playlists to a
/// deleted owner; a hand-over that fails after the user row is gone still
/// can. Upstream has no repair: its deletion makes one only when it hands a
/// playlist to the share of a user already gone, so adopted databases can
/// hold a few too. Unowned
/// playlists (no owner, or the empty GUID: made with an API key or resolved
/// from files) are left alone. Ids are compared parsed, so an owner stored
/// in another spelling of a user's id is not taken for a missing one.
///
/// Runs once. Before the first change the database file is copied once to
/// `<db>.pre-orphaned-playlists`, as before a table-rebuilding migration;
/// the private playlists it deletes come back only from that copy. When an
/// owner's playlists cannot all be disposed of, the repair is not marked
/// done and the next boot finds what is left.
///
/// Returns how many missing owners' playlists were disposed of.
///
/// # Errors
/// Returns [`ServiceError`] if a query, the snapshot or the marker write
/// fails.
pub async fn remove_orphaned_playlists(
    db: &Database,
    playlists: &dyn PlaylistManager,
) -> Result<usize, ServiceError> {
    const KEY: &str = ORPHANED_PLAYLIST_OWNERS_KEY;
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    // Owners before users: a user the previous version adds meanwhile is
    // read with the users, so their new playlist never looks orphaned.
    let owners: BTreeSet<Uuid> = sql::query_scalar::<String>(
        r#"SELECT DISTINCT p."OwnerUserId" FROM "FerrofinPlaylists" p
           JOIN "BaseItems" bi ON bi."Id" = p."PlaylistId"
           WHERE p."OwnerUserId" IS NOT NULL"#,
    )
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?
    .iter()
    .filter_map(|id| Uuid::parse_str(id).ok())
    .filter(|owner| !owner.is_nil())
    .collect();
    if owners.is_empty() {
        done(db, KEY).await?;
        return Ok(0);
    }
    let users: HashSet<Uuid> = sql::query_scalar::<String>(r#"SELECT "Id" FROM "Users""#)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)?
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect();
    if users.is_empty() {
        // Every owner would look missing: never delete on that.
        tracing::warn!(
            "playlists have owners but no user could be read; \
             the playlists of missing owners are left until the next boot"
        );
        return Ok(0);
    }
    let owners: Vec<Uuid> = owners
        .into_iter()
        .filter(|owner| !users.contains(owner))
        .collect();
    if owners.is_empty() {
        done(db, KEY).await?;
        return Ok(0);
    }
    if let Some(backup) = db
        .snapshot_once(ORPHANED_PLAYLISTS_SNAPSHOT_EXTENSION)
        .await?
    {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before disposing of playlists whose owner no longer exists"
        );
    }
    let mut disposed = 0;
    for &owner in &owners {
        match playlists.remove_playlists(owner).await {
            Ok(()) => {
                tracing::debug!(
                    user_id = %owner,
                    "disposed of the playlists of a user who no longer exists"
                );
                disposed += 1;
            }
            Err(err) => tracing::warn!(
                %err,
                user_id = %owner,
                "could not hand over or delete every playlist of a user who no longer \
                 exists; the next boot tries again"
            ),
        }
    }
    if disposed == owners.len() {
        done(db, KEY).await?;
    }
    Ok(disposed)
}

/// [`remove_orphaned_playlists`] and its log line, for the composition root.
/// A failure is a warning and never stops the boot: the playlists stay as
/// they were, and the next boot tries again. Returns whether it finished:
/// `false` after a failure it warned about, here or when no user could be
/// read.
pub async fn run_remove_orphaned_playlists(db: &Database, playlists: &dyn PlaylistManager) -> bool {
    let result = remove_orphaned_playlists(db, playlists).await;
    match &result {
        Ok(0) => {}
        Ok(users) => tracing::info!(
            users,
            "disposed of the playlists of users who no longer exist"
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not dispose of the playlists of users who no longer exist; \
             the next boot tries again"
        ),
    }
    result.is_ok() && matches!(finished(db, ORPHANED_PLAYLIST_OWNERS_KEY).await, Ok(true))
}

#[cfg(test)]
mod orphaned_playlists_tests;

/// The folders Jellyfin 12.0's `CleanupOrphanedExternalData`
/// (`Jellyfin.Server/Migrations/Routines/20260525010000_CleanupOrphanedExternalData.cs`)
/// sweeps, as this server resolves them.
#[derive(Debug, Clone)]
pub struct ExtractedDataRoots {
    /// `IApplicationPaths.DataPath`, whose `attachments` and `subtitles`
    /// folders hold the extracted attachment and subtitle caches.
    pub data: PathBuf,
    /// `IApplicationPaths.TrickplayPath` (`{data}/trickplay`): the trickplay
    /// tiles not saved beside the media.
    pub trickplay: PathBuf,
    /// `IServerApplicationPaths.InternalMetadataPath`, whose `library` folder
    /// holds each item's chapter images.
    pub internal_metadata: PathBuf,
}

impl ExtractedDataRoots {
    /// Upstream's four `CleanupGuidIndexedRoot` calls, in its order: each
    /// root's label, path, and the subfolder of an orphan's folder that goes
    /// (the whole folder when `None`).
    fn sweeps(&self) -> [(&'static str, PathBuf, Option<&'static str>); 4] {
        [
            ("attachment", self.data.join("attachments"), None),
            ("subtitle", self.data.join("subtitles"), None),
            ("trickplay", self.trickplay.clone(), None),
            (
                "chapter image",
                self.internal_metadata.join("library"),
                Some("chapters"),
            ),
        ]
    }
}

/// The `FerrofinMeta` key of [`cleanup_orphaned_external_data`].
const ORPHANED_EXTERNAL_DATA_KEY: &str = "orphaned_external_data_cleaned_v150";

/// Upstream's `ProgressLogStep`: the sweep logs its progress every this many
/// directories it examines under a root.
const ORPHAN_SWEEP_PROGRESS_STEP: usize = 500;

/// The one-shot port of Jellyfin 12.0's `CleanupOrphanedExternalData`: the
/// extracted data earlier versions left behind for items that are no longer
/// stored. Under each of its roots ([`ExtractedDataRoots`]) it walks the
/// two-character prefix folders and their `{id}` folders, and removes each
/// `{id}` folder — under the metadata root only its `chapters` folder —
/// whose id no `BaseItems` row has. Nothing else is touched: a folder whose
/// name is not two characters at the first level, or not an id at the
/// second, stays, and so does the art in an `{id}` folder, as do the
/// `{metadata}/library/{GUID}` art folders earlier builds wrote and every
/// trickplay folder saved beside the media.
///
/// Runs once on every database, Ferrofin's own and adopted ones alike:
/// every Ferrofin before this one left these folders behind when a library
/// scan removed an item. A database Jellyfin 12 already swept has nothing
/// left to find.
///
/// It reads the database, never the library locations or the media, so a
/// location that is unreachable cannot make it remove anything: an item
/// under it keeps its row, and its folders with it.
///
/// Unlike upstream, the stored ids are read again after a root's walk, and
/// a folder whose item was stored in between stays: the previous version
/// can still be scanning during a rolling update, and its new items'
/// extracted data must not go. An id folder is read as `Guid.TryParse`
/// reads it, in the spellings both parsers take: 32 hex digits, hyphenated
/// or braced, in either case. And where upstream's walk throws on a folder
/// it cannot read and fails the start, this one logs it, passes over that
/// folder, and leaves the sweep to run again on the next start; only a root
/// that does not exist counts as swept.
///
/// Returns the number of folders removed.
///
/// # Errors
/// Returns [`ServiceError`] if the stored ids cannot be read or the
/// bookkeeping write fails; the sweep is not marked done then.
#[tracing::instrument(skip_all, name = "cleanup_orphaned_external_data")]
pub async fn cleanup_orphaned_external_data(
    db: &Database,
    roots: &ExtractedDataRoots,
) -> Result<usize, ServiceError> {
    if !once_on_sqlite(db, ORPHANED_EXTERNAL_DATA_KEY).await? {
        return Ok(0);
    }
    let known = std::sync::Arc::new(stored_item_ids(db).await?);
    let mut removed = 0;
    let mut complete = true;
    for (label, root, subfolder) in roots.sweeps() {
        let swept = sweep_orphaned_root(db, label, root, subfolder, &known).await?;
        removed += swept.removed;
        complete &= swept.complete;
    }
    if complete {
        done(db, ORPHANED_EXTERNAL_DATA_KEY).await?;
    }
    Ok(removed)
}

/// [`cleanup_orphaned_external_data`] and its summary line, for the
/// composition root. Returns whether it finished: `false` when a folder could
/// not be read (it warned), and the next start sweeps again.
///
/// # Errors
/// Returns [`ServiceError`] if the sweep fails.
pub async fn run_cleanup_orphaned_external_data(
    db: &Database,
    roots: &ExtractedDataRoots,
) -> Result<bool, ServiceError> {
    let removed = cleanup_orphaned_external_data(db, roots).await?;
    if removed > 0 {
        tracing::info!(
            folders = removed,
            "removed extracted data of items that no longer exist"
        );
    }
    finished(db, ORPHANED_EXTERNAL_DATA_KEY).await
}

/// Every stored item's id (`context.BaseItems.Select(b => b.Id)`).
async fn stored_item_ids(db: &Database) -> Result<HashSet<Uuid>, ServiceError> {
    let ids: Vec<String> = sql::query_scalar(r#"SELECT "Id" FROM "BaseItems""#)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)?;
    Ok(ids
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect())
}

/// What one root's sweep did.
#[derive(Debug, Default)]
struct RootSweep {
    /// The orphaned folders removed.
    removed: usize,
    /// Whether every folder under the root could be read: a sweep with a
    /// part it could not read runs again on the next start.
    complete: bool,
}

/// What one root's walk found.
#[derive(Debug, Default)]
struct RootWalk {
    /// How many `{id}` folders it examined.
    scanned: usize,
    /// Each orphan's id, with the folder to remove.
    orphans: Vec<(Uuid, PathBuf)>,
    /// Whether every folder under the root could be read.
    complete: bool,
}

/// `CleanupGuidIndexedRoot` for one root: the walk on the blocking pool,
/// then — the stored ids read again — the removals.
async fn sweep_orphaned_root(
    db: &Database,
    label: &'static str,
    root: PathBuf,
    subfolder: Option<&'static str>,
    known: &std::sync::Arc<HashSet<Uuid>>,
) -> Result<RootSweep, ServiceError> {
    // `Directory.Exists` resolves a relative root against the working
    // directory, and so does this: every folder removed is absolute.
    let root = match std::path::absolute(&root) {
        Ok(root) => root,
        Err(err) => {
            tracing::warn!(data = label, path = %root.display(), %err, "could not resolve an extracted-data folder; it is swept on the next start");
            return Ok(RootSweep::default());
        }
    };
    let walk_known = std::sync::Arc::clone(known);
    let walk_root = root.clone();
    let walk = tokio::task::spawn_blocking(move || {
        orphaned_folders(label, &walk_root, subfolder, &walk_known)
    })
    .await
    .map_err(|err| ServiceError::Backend(format!("sweeping orphaned {label} data: {err}")))?;
    let removed = if walk.orphans.is_empty() {
        0
    } else {
        let stored = stored_item_ids(db).await?;
        let orphans: Vec<PathBuf> = walk
            .orphans
            .into_iter()
            .filter(|(id, _)| !stored.contains(id))
            .map(|(_, folder)| folder)
            .collect();
        tokio::task::spawn_blocking(move || remove_orphaned_folders(&orphans))
            .await
            .map_err(|err| {
                ServiceError::Backend(format!("removing orphaned {label} data: {err}"))
            })?
    };
    tracing::info!(
        data = label,
        path = %root.display(),
        scanned = walk.scanned,
        removed,
        complete = walk.complete,
        "finished the orphaned extracted-data cleanup"
    );
    Ok(RootSweep {
        removed,
        complete: walk.complete,
    })
}

/// The walk of one root (`CleanupGuidIndexedRoot`'s loops): each `{id}`
/// folder under a two-character folder whose id is not in `known`, with the
/// folder to remove (`{id}/{subfolder}`, only where it exists). A root that
/// does not exist is a complete, empty walk; one that cannot be read, or a
/// folder or entry under it that cannot be, makes it incomplete (logged),
/// and the rest is still walked.
fn orphaned_folders(
    label: &str,
    root: &Path,
    subfolder: Option<&str>,
    known: &HashSet<Uuid>,
) -> RootWalk {
    let mut walk = RootWalk {
        complete: true,
        ..RootWalk::default()
    };
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            tracing::info!(data = label, path = %root.display(), "skipping the orphaned extracted-data cleanup: not a folder");
            return walk;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::info!(data = label, path = %root.display(), "skipping the orphaned extracted-data cleanup: the folder does not exist");
            return walk;
        }
        Err(err) => {
            tracing::warn!(data = label, path = %root.display(), %err, "could not read an extracted-data folder; it is swept on the next start");
            walk.complete = false;
            return walk;
        }
    }
    tracing::info!(data = label, path = %root.display(), "looking for orphaned extracted data");
    let Some(prefixes) = list_folder(label, root, &mut walk) else {
        return walk;
    };
    for prefix in prefixes {
        // `prefixName.Length != 2`, in UTF-16 code units as .NET counts.
        let two_characters = prefix
            .file_name()
            .is_some_and(|name| name.to_string_lossy().encode_utf16().count() == 2);
        if !two_characters || !prefix.is_dir() {
            continue;
        }
        let Some(folders) = list_folder(label, &prefix, &mut walk) else {
            continue;
        };
        for folder in folders {
            if !folder.is_dir() {
                continue;
            }
            walk.scanned += 1;
            if walk.scanned.is_multiple_of(ORPHAN_SWEEP_PROGRESS_STEP) {
                tracing::info!(
                    data = label,
                    scanned = walk.scanned,
                    found = walk.orphans.len(),
                    "looking for orphaned extracted data"
                );
            }
            let Some(id) = folder
                .file_name()
                .and_then(|name| folder_guid(&name.to_string_lossy()))
            else {
                continue;
            };
            if known.contains(&id) {
                continue;
            }
            let target = match subfolder {
                Some(sub) => folder.join(sub),
                None => folder,
            };
            if subfolder.is_some() && !target.is_dir() {
                continue;
            }
            walk.orphans.push((id, target));
        }
    }
    walk
}

/// The entries of `folder`, or `None` when it cannot be listed; a listing,
/// or an entry of it, that fails marks `walk` incomplete (logged).
fn list_folder(label: &str, folder: &Path, walk: &mut RootWalk) -> Option<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(data = label, path = %folder.display(), %err, "could not list an extracted-data folder; it is swept on the next start");
            walk.complete = false;
            return None;
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(err) => {
                tracing::warn!(data = label, path = %folder.display(), %err, "could not read an entry of an extracted-data folder; it is swept on the next start");
                walk.complete = false;
            }
        }
    }
    Some(paths)
}

/// `Guid.TryParse` of a folder name, over the spellings it shares with
/// [`Uuid::parse_str`]: 32 hex digits, hyphenated, or hyphenated in braces,
/// in either case. A `urn:uuid:` name, which .NET does not parse, is not an
/// id; nor is .NET's parenthesised or hex-array form, which the server never
/// writes: such a folder stays.
fn folder_guid(name: &str) -> Option<Uuid> {
    if !matches!(name.len(), 32 | 36 | 38) {
        return None;
    }
    Uuid::parse_str(name).ok()
}

/// `TryDelete` for each orphaned folder: a folder that cannot be removed is
/// logged and passed over. Never a root, an empty or a relative path
/// ([`crate::item_deletion::is_deletable_path`]). Returns how many went.
fn remove_orphaned_folders(folders: &[PathBuf]) -> usize {
    let mut removed = 0;
    for folder in folders {
        if !crate::item_deletion::is_deletable_path(folder) {
            tracing::warn!(path = %folder.display(), "refusing to delete an orphaned folder at a root or relative path");
            continue;
        }
        match std::fs::remove_dir_all(folder) {
            Ok(()) => {
                tracing::debug!(path = %folder.display(), "removed an orphaned folder");
                removed += 1;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(path = %folder.display(), %err, "could not delete an orphaned folder");
            }
        }
    }
    removed
}

/// The items `CleanupItemsFromDeletedLibraries` deletes: those whose
/// `TopParentId` names no stored item and none of `folders`, each with its
/// stored path.
///
/// Two passes over the items in one read transaction, so both see the same
/// rows: the stored ids first, then the items whose top parent is not among
/// them. Holding every item's id, top parent and path text to decide was
/// about 8 MiB at 28,000 items, at the top of the adoption boot's memory.
async fn items_from_deleted_libraries(
    db: &Database,
    folders: &[VirtualFolderInfo],
) -> Result<Vec<(Uuid, Option<String>)>, ServiceError> {
    use futures_util::TryStreamExt;
    let mut tx = db.pool().begin().await.map_err(db_err)?;
    let mut stored: BTreeSet<Uuid> = folders
        .iter()
        .filter_map(|folder| Uuid::parse_str(folder.item_id.as_deref()?).ok())
        .collect();
    {
        let mut ids =
            sql::query_scalar::<String>(r#"SELECT "Id" FROM "BaseItems""#).fetch(&mut *tx);
        while let Some(id) = ids.try_next().await.map_err(db_err)? {
            stored.extend(Uuid::parse_str(&id).ok());
        }
    }
    let mut orphaned = Vec::new();
    {
        let mut rows = sql::query_as::<(String, Option<String>, Option<String>)>(
            r#"SELECT "Id", "TopParentId", "Path" FROM "BaseItems""#,
        )
        .fetch(&mut *tx);
        while let Some((id, top, path)) = rows.try_next().await.map_err(db_err)? {
            let Some(top) = top.as_deref().and_then(|top| Uuid::parse_str(top).ok()) else {
                continue;
            };
            let Ok(id) = Uuid::parse_str(&id) else {
                continue;
            };
            if stored.contains(&top) {
                continue;
            }
            tracing::debug!(item_id = %id, path = ?path, top_parent_id = %top, "removing item: its library is gone");
            orphaned.push((id, path));
        }
    }
    tx.commit().await.map_err(db_err)?;
    Ok(orphaned)
}

/// The items `CleanupStaleFileEntries` deletes from the stored ones, with
/// `folders` the library definitions on disk: see [`sweep_missing_items`].
/// The file checks run on the blocking pool.
///
/// Every file-backed item is held for the checks, so each is held small: its
/// id parsed as the rows stream in (an id that does not parse is never
/// checked) and its stored path, expanded only when it is checked. Holding
/// the id text and an expanded copy of every path beside the stored one was
/// about 9 MiB at 24,000 items, at the top of the adoption boot's memory.
async fn stale_file_items(
    db: &Database,
    folders: &[VirtualFolderInfo],
    paths: &VirtualPathExpander,
    internal_metadata: &str,
    user_views: &str,
) -> Result<Vec<(Uuid, Option<String>)>, ServiceError> {
    use futures_util::TryStreamExt;
    let mut rows: Vec<(Uuid, String)> = Vec::new();
    {
        let mut stored = sql::query_as::<(String, String)>(
            r#"SELECT "Id", "Path" FROM "BaseItems"
               WHERE "Path" IS NOT NULL AND "Path" <> '' AND NOT "IsFolder" AND NOT "IsVirtualItem""#,
        )
        .fetch(db.pool());
        while let Some((id, path)) = stored.try_next().await.map_err(db_err)? {
            if let Ok(id) = Uuid::parse_str(&id) {
                rows.push((id, path));
            }
        }
    }
    let in_missing_libraries = items_in_missing_libraries(db, folders, paths, user_views).await?;
    let locations: Vec<String> = folders
        .iter()
        .flat_map(|folder| folder.locations.iter().cloned())
        .collect();
    let internal_metadata = ordinal_ignore_case_key(internal_metadata);
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || {
        stale_among(
            &rows,
            &paths,
            &locations,
            &internal_metadata,
            &in_missing_libraries,
        )
    })
    .await
    .map_err(|err| ServiceError::Backend(format!("checking items for missing files: {err}")))
}

/// Whether a library location's listing yields a readable first entry: an
/// empty folder, or one whose first entry fails to read (a share that opens
/// but errors on listing, a stale NFS handle), looks like storage that did
/// not mount, and its items are kept.
fn lists_an_entry<T>(mut entries: impl Iterator<Item = std::io::Result<T>>) -> bool {
    matches!(entries.next(), Some(Ok(_)))
}

/// [`stale_file_items`]' decision over `rows` (id, stored path, which
/// `paths` expands): the library `locations`, the internal metadata directory
/// folded by `ordinal_ignore_case_key`, and the items under a library whose
/// definition is gone.
fn stale_among(
    rows: &[(Uuid, String)],
    paths: &VirtualPathExpander,
    locations: &[String],
    internal_metadata: &str,
    in_missing_libraries: &BTreeSet<Uuid>,
) -> Vec<(Uuid, Option<String>)> {
    let (mut accessible, mut inaccessible) = (Vec::new(), Vec::new());
    for location in locations {
        if std::fs::read_dir(location).is_ok_and(lists_an_entry) {
            accessible.push(ordinal_ignore_case_key(location));
        } else {
            tracing::warn!(
                path = %location,
                "library location is inaccessible or empty; skipping file existence checks for items under it"
            );
            inaccessible.push(ordinal_ignore_case_key(location));
        }
    }
    let can_remove_unrooted = inaccessible.is_empty() && !accessible.is_empty();
    let under = |path: &str, roots: &[String]| roots.iter().any(|root| path.starts_with(root));
    let (mut stale, mut unrooted) = (Vec::new(), 0usize);
    let (mut skipped_unrooted, mut skipped_missing_library, mut unreadable) =
        (0usize, 0usize, 0usize);
    tracing::info!(total = rows.len(), "checking items for missing files");
    for (checked, (item, stored)) in rows.iter().enumerate() {
        if checked > 0 && checked % FILE_CHECK_PROGRESS_STEP == 0 {
            tracing::debug!(
                checked,
                total = rows.len(),
                stale = stale.len(),
                "checking for missing files"
            );
        }
        let item = *item;
        let path = paths.expand_cow(stored);
        let path = path.as_ref();
        let folded = ordinal_ignore_case_key(path);
        if folded.starts_with(internal_metadata) {
            continue;
        }
        if under(&folded, &accessible) {
            // A folder covers a DVD or Blu-ray rip stored by its folder. Only a
            // path the filesystem reports absent goes: an I/O error keeps the item.
            match Path::new(path).try_exists() {
                Ok(true) => {}
                Ok(false) => {
                    tracing::debug!(item_id = %item, path = %path, "removing item: its file no longer exists");
                    stale.push((item, Some(stored.clone())));
                }
                Err(err) => {
                    tracing::debug!(item_id = %item, path = %path, %err, "keeping item: its path could not be checked");
                    unreadable += 1;
                }
            }
        } else if !under(&folded, &inaccessible) {
            if in_missing_libraries.contains(&item) {
                skipped_missing_library += 1;
            } else if can_remove_unrooted {
                tracing::debug!(item_id = %item, path = %path, "removing item: its path is outside every library location");
                stale.push((item, Some(stored.clone())));
                unrooted += 1;
            } else {
                skipped_unrooted += 1;
            }
        }
    }
    if unreadable > 0 {
        tracing::warn!(
            items = unreadable,
            "keeping items whose path could not be checked (an I/O error under a readable library location)"
        );
    }
    if skipped_missing_library > 0 {
        tracing::warn!(
            items = skipped_missing_library,
            "keeping items whose library definition is missing; restore the definition or recreate the library"
        );
    }
    if skipped_unrooted > 0 {
        tracing::warn!(
            items = skipped_unrooted,
            unavailable_locations = inaccessible.len(),
            "keeping items outside every library location while a location is unavailable or none resolved"
        );
    }
    if !stale.is_empty() {
        tracing::info!(items = stale.len(), unrooted, "found stale items to remove");
    }
    stale
}

/// `MigrateLinkedChildren.GetItemsInMissingLibraries`: the items whose
/// ancestors include a library (`CollectionFolder` row) whose definition
/// folder, `{user views}/{name}` for a name in `folders`, is gone.
async fn items_in_missing_libraries(
    db: &Database,
    folders: &[VirtualFolderInfo],
    paths: &VirtualPathExpander,
    user_views: &str,
) -> Result<BTreeSet<Uuid>, ServiceError> {
    let live: BTreeSet<String> = folders
        .iter()
        .filter_map(|folder| folder.name.as_deref())
        .map(|name| ordinal_ignore_case_key(&Path::new(user_views).join(name).to_string_lossy()))
        .collect();
    let libraries: Vec<(String, String)> = sql::query_as(
        r#"SELECT "Id", "Path" FROM "BaseItems" WHERE "Type" = ?1 AND "Path" IS NOT NULL"#,
    )
    .bind(
        stored_type_name(BaseItemKind::CollectionFolder).ok_or_else(|| {
            ServiceError::Backend("no stored type name for CollectionFolder".to_owned())
        })?,
    )
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    let missing: Vec<String> = libraries
        .into_iter()
        .filter(|(_, path)| !live.contains(&ordinal_ignore_case_key(&paths.expand(path))))
        .map(|(id, _)| id)
        .collect();
    if missing.is_empty() {
        return Ok(BTreeSet::new());
    }
    tracing::warn!(
        libraries = missing.len(),
        path = %user_views,
        "library definitions known to the database are not in the user views folder"
    );
    let missing =
        serde_json::to_string(&missing).map_err(|e| ServiceError::Backend(e.to_string()))?;
    let items: Vec<String> = sql::query_scalar(
        r#"SELECT "ItemId" FROM "AncestorIds" WHERE "ParentItemId" IN (SELECT value FROM json_each(?1))"#,
    )
    .bind(missing)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    Ok(items
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect())
}

/// Deletes `items` (each with its stored path, for the log) through the
/// library manager as `MigrateLinkedChildren.DeleteItems` does, after the
/// sweep's database snapshot. Returns how many deletes succeeded; `what`
/// names the set in the progress lines.
async fn delete_swept(
    db: &Database,
    library: &dyn LibraryManager,
    items: &[(Uuid, Option<String>)],
    what: &str,
) -> Result<usize, ServiceError> {
    if items.is_empty() {
        return Ok(0);
    }
    if let Some(backup) = db.snapshot_once(SWEEP_SNAPSHOT_EXTENSION).await? {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before removing items whose library or file is gone"
        );
    }
    let options = DeleteOptions {
        delete_file_location: false,
        delete_from_external_provider: false,
        allow_item_by_name: false,
    };
    let mut deleted = 0;
    for (index, (id, _path)) in items.iter().enumerate() {
        if index > 0 && index % DELETE_PROGRESS_STEP == 0 {
            tracing::debug!(what, done = index, total = items.len(), "removing items");
        }
        match library.delete_item(*id, &options).await {
            Ok(()) => deleted += 1,
            Err(err) => {
                tracing::warn!(item_id = %id, %err, what, "skipping an item: delete failed");
            }
        }
    }
    Ok(deleted)
}

/// Where a re-keyed row's id-named folders live, and the expander (`reverse`)
/// that gives the form a path under them is saved in.
struct FolderRoots<'a> {
    virtual_paths: &'a VirtualPathExpander,
    art_root: Option<&'a Path>,
    path_manager: Option<&'a dyn PathManager>,
}

/// One owned row and its owner, both as stored.
struct OwnedPair {
    owner: GroupRow,
    child: GroupRow,
    /// The other rows at the child's path, standing for the same file.
    others: Vec<GroupRow>,
    /// Whether the repair moved the child to a new id (or folded it into
    /// the row there): it is the owner's newly made row.
    rekeyed: bool,
}

/// The extension of the database snapshot [`rehome_local_versions`] takes
/// (`jellyfin.db.pre-rehome`).
const SNAPSHOT_EXTENSION: &str = "db.pre-rehome";

/// The stored type names of [`GROUPED_KINDS`].
fn grouped_type_names() -> Vec<&'static str> {
    GROUPED_KINDS
        .iter()
        .filter_map(|kind| stored_type_name(*kind))
        .collect()
}

/// Whether two paths are files of one folder.
fn same_folder(a: &str, b: &str) -> bool {
    Path::new(a).parent() == Path::new(b).parent()
}

/// The stored videos of [`GROUPED_KINDS`] that are no extra and whose `Data`
/// path list `key` (`LocalAlternateVersions`, `AdditionalParts`) holds an
/// entry. Jellyfin 10.11 writes both lists, empty, into every video's
/// `Data`, so the list is tested in SQL: reading the `Data` of every video
/// to find the few with versions held megabytes through the boot (each pass
/// about 8 MiB at 10,500 videos). A `Data` that is not JSON yields no paths
/// ([`data_paths`]) and is left out.
async fn listing_videos(db: &Database, key: &str) -> Result<Vec<GroupRow>, ServiceError> {
    let types = grouped_type_names();
    let rows: Vec<GroupRow> = sql::query_as(
        r#"SELECT "Id", "Type", "Path", "Data" FROM "BaseItems"
           WHERE "Type" IN (?1, ?2, ?3, ?4) AND "ExtraType" IS NULL AND "Path" IS NOT NULL
             AND "Data" IS NOT NULL AND instr("Data", ?5) > 0
             AND json_array_length(CASE WHEN json_valid("Data") THEN "Data" END, ?6) > 0
           ORDER BY "Id""#,
    )
    .bind(types[0])
    .bind(types[1])
    .bind(types[2])
    .bind(types[3])
    .bind(format!("\"{key}\""))
    .bind(format!("$.{key}"))
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    Ok(rows)
}

/// The paths of `row`'s `Data` list `key`.
fn data_paths(row: &GroupRow, key: &str) -> Vec<String> {
    parse_data(row.data.as_deref())
        .get(key)
        .and_then(Value::as_array)
        .map_or_default(|paths| {
            paths
                .iter()
                .filter_map(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect()
        })
}

/// The stored rows standing for the file at `path` beside `owner`: the
/// videos there that are no extra, by id.
async fn rows_at(db: &Database, path: &str, owner: &str) -> Result<Vec<GroupRow>, ServiceError> {
    let video_types = [
        stored_type_name(BaseItemKind::Movie).unwrap_or_default(),
        stored_type_name(BaseItemKind::MusicVideo).unwrap_or_default(),
        stored_type_name(BaseItemKind::Video).unwrap_or_default(),
        stored_type_name(BaseItemKind::Episode).unwrap_or_default(),
    ];
    sql::query_as(
        r#"SELECT "Id", "Type", "Path", "Data" FROM "BaseItems"
           WHERE "Path" = ?1 AND "Id" <> ?2 AND "ExtraType" IS NULL
             AND "Type" IN (?3, ?4, ?5, ?6)
           ORDER BY "Id""#,
    )
    .bind(path)
    .bind(owner)
    .bind(video_types[0])
    .bind(video_types[1])
    .bind(video_types[2])
    .bind(video_types[3])
    .fetch_all(db.pool())
    .await
    .map_err(db_err)
}

/// The pair of `owner` and the rows at `path`: the child is the row of
/// `child_type` (the type it is to have) when one is there, else the first.
fn pair_of(owner: &GroupRow, mut rows: Vec<GroupRow>, child_type: &str) -> Option<OwnedPair> {
    let at = rows
        .iter()
        .position(|row| row.type_ == child_type)
        .unwrap_or(0);
    if rows.is_empty() {
        return None;
    }
    let child = rows.remove(at);
    Some(OwnedPair {
        owner: GroupRow {
            id: owner.id.clone(),
            type_: owner.type_.clone(),
            path: owner.path.clone(),
            data: None,
        },
        child,
        others: rows,
        rekeyed: false,
    })
}

/// Every local version and its primary, one per path: the paths of the
/// primary's `LocalAlternateVersions`, then those of its `ChildType` 2
/// links' children — each in the primary's folder, a path counted once
/// (its first primary, by id), none at which a primary stands that is
/// itself listed here.
async fn version_pairs(db: &Database) -> Result<Vec<OwnedPair>, ServiceError> {
    let [_, local_versions] = crate::item_data::RESOLVED_VIDEO_PATH_LISTS;
    let mut primaries: BTreeMap<String, GroupRow> = BTreeMap::new();
    for owner in listing_videos(db, local_versions).await? {
        primaries.insert(owner.id.clone(), owner);
    }
    let mut wanted: Vec<(String, String)> = Vec::new();
    for owner in primaries.values() {
        for path in data_paths(owner, local_versions) {
            wanted.push((owner.id.clone(), path));
        }
    }
    let types = grouped_type_names();
    let linked: Vec<(String, String, Option<String>, String)> = sql::query_as(
        r#"SELECT p."Id", p."Type", p."Path", c."Path"
           FROM "LinkedChildren" lc
           JOIN "BaseItems" p ON p."Id" = lc."ParentId"
           JOIN "BaseItems" c ON c."Id" = lc."ChildId"
           WHERE lc."ChildType" = ?1 AND p."Type" IN (?2, ?3, ?4, ?5) AND p."ExtraType" IS NULL
             AND c."ExtraType" IS NULL AND c."Path" IS NOT NULL AND p."Path" IS NOT NULL
           ORDER BY lc."ParentId", lc."SortOrder""#,
    )
    .bind(LOCAL_ALTERNATE_VERSION)
    .bind(types[0])
    .bind(types[1])
    .bind(types[2])
    .bind(types[3])
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    for (id, type_, path, child_path) in linked {
        primaries.entry(id.clone()).or_insert_with(|| GroupRow {
            id: id.clone(),
            type_,
            path,
            data: None,
        });
        wanted.push((id, child_path));
    }
    let owners: BTreeSet<String> = wanted.iter().map(|(owner, _)| owner.clone()).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut pairs: Vec<OwnedPair> = Vec::new();
    for (owner, path) in wanted {
        let Some(primary) = primaries.get(&owner) else {
            continue;
        };
        let in_folder = primary
            .path
            .as_deref()
            .is_some_and(|p| p != path && same_folder(p, &path));
        if !in_folder || seen.contains(&path) {
            continue;
        }
        let rows = rows_at(db, &path, &owner).await?;
        if rows.iter().any(|row| owners.contains(&row.id)) {
            continue;
        }
        seen.insert(path);
        pairs.extend(pair_of(primary, rows, &primary.type_));
    }
    Ok(pairs)
}

/// Every stacked part and its video, one per path: the paths of a video's
/// `AdditionalParts`, a path counted once.
async fn part_pairs(db: &Database) -> Result<Vec<OwnedPair>, ServiceError> {
    let [additional_parts, _] = crate::item_data::RESOLVED_VIDEO_PATH_LISTS;
    let video = stored_type_name(BaseItemKind::Video).unwrap_or_default();
    let mut pairs: Vec<OwnedPair> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for owner in listing_videos(db, additional_parts).await? {
        for path in data_paths(&owner, additional_parts) {
            if !seen.insert(path.clone()) {
                continue;
            }
            pairs.extend(pair_of(&owner, rows_at(db, &path, &owner.id).await?, video));
        }
    }
    Ok(pairs)
}

/// One [`rekey_rows`] call of [`rekey_to_owner_kind`]: how its moves change
/// their items, the moves, and each move's folders by target id.
type RekeyBatch = (RekeyKind, Vec<ItemRekey>, Vec<(Uuid, MovedFolders)>);

/// One child's move to its owner's kind: the id that kind derives for its
/// path, the stored type name, the path, and the rows there not at that id.
type RekeyTarget = (Uuid, &'static str, String, Vec<(Uuid, String)>);

/// Where `pair`'s file moves when it is not stored as `kind` (none: its
/// owner's type) alone at that kind's id: the id the kind derives for its
/// path, with the rows at the path standing elsewhere — as the scan's
/// re-key groups them ([`rekey_source`] picks which one moves).
fn rekey_target(
    derivation: &IdDerivation,
    pair: &OwnedPair,
    kind: Option<BaseItemKind>,
) -> Option<RekeyTarget> {
    let target_kind = kind.or_else(|| kind_from_type_name(&pair.owner.type_))?;
    let path = pair.child.path.as_deref()?;
    let type_name = stored_type_name(target_kind)?;
    let to = derive_item_id_with(derivation, target_kind, path)?;
    let others: Vec<(Uuid, String)> = std::iter::once(&pair.child)
        .chain(&pair.others)
        .filter_map(|row| {
            Uuid::parse_str(&row.id)
                .ok()
                .map(|id| (id, row.type_.clone()))
        })
        .filter(|(id, _)| *id != to)
        .collect();
    // A lone row of the kind keeps its id (an id derived otherwise is the
    // database's own derivation, not a kind change).
    let at_target = others.len() < pair.others.len() + 1;
    let lone_of_kind = !at_target && others.len() == 1 && others[0].1 == type_name;
    if others.is_empty() || lone_of_kind {
        return None;
    }
    Some((to, type_name, path.to_owned(), others))
}

/// Whether any of `pairs` has something to change: a child to move to its
/// owner's kind (`kind`, none: the owner's type), or one not in its owner's
/// shape ([`place_differs`]).
async fn needs_work(
    db: &Database,
    derivation: &IdDerivation,
    pairs: &[OwnedPair],
    kind: Option<BaseItemKind>,
) -> Result<bool, ServiceError> {
    let mut conn = db.pool().acquire().await.map_err(db_err)?;
    for pair in pairs {
        if rekey_target(derivation, pair, kind).is_some()
            || place_differs(&mut conn, pair, kind.is_none()).await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the row `id` is stored.
async fn stored(db: &Database, id: Uuid) -> Result<bool, ServiceError> {
    let row: Option<String> = sql::query_scalar(r#"SELECT "Id" FROM "BaseItems" WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .fetch_optional(db.pool())
        .await
        .map_err(db_err)?;
    Ok(row.is_some())
}

/// Moves each pair's file to the id its owner's kind (`kind`, none: the
/// owner's type) derives for its path ([`rekey_target`]) — the scan's
/// re-key ([`rekey_rows`]) with its folders ([`move_item_folders`]): of the
/// rows standing for it, the one the scan's rule keeps ([`rekey_source`]:
/// what users made of each, a stored target winning unless bare) takes the
/// id and the others fold into it. A 10.11 local version stored as a
/// `Video` moving only changes representation ([`RekeyKind::Represented`]:
/// its refresh stamp and provider ids stay); any other move is a change of
/// kind ([`RekeyKind::Changed`]). Returns the pairs with their children's
/// ids as they now are (a move not made drops its pair: the rows stay as
/// they were, for the scan), the number of moves made, and whether every
/// batch went through — a failed one is undone, its folders back where they
/// were, and logged.
async fn rekey_to_owner_kind(
    db: &Database,
    derivation: &IdDerivation,
    folders: &FolderRoots<'_>,
    pairs: Vec<OwnedPair>,
    kind: Option<BaseItemKind>,
) -> Result<(Vec<OwnedPair>, usize, bool), ServiceError> {
    // Everything read before any folder moves.
    let mut planned: Vec<Option<(RekeyTarget, bool)>> = Vec::with_capacity(pairs.len());
    let mut contested: Vec<Uuid> = Vec::new();
    for pair in &pairs {
        let Some(target) = rekey_target(derivation, pair, kind) else {
            planned.push(None);
            continue;
        };
        let to_stored = stored(db, target.0).await?;
        if to_stored || target.3.len() > 1 {
            contested.extend(target.3.iter().map(|(id, _)| *id));
            contested.push(target.0);
        }
        planned.push(Some((target, to_stored)));
    }
    let weights: HashMap<Uuid, ItemUserWeight> = user_weights(db, &contested)
        .await?
        .into_iter()
        .map(|weight| (weight.id, weight))
        .collect();
    let video = stored_type_name(BaseItemKind::Video);
    let mut batches: [RekeyBatch; 2] = [
        (RekeyKind::Represented, Vec::new(), Vec::new()),
        (RekeyKind::Changed, Vec::new(), Vec::new()),
    ];
    for ((to, type_name, path, rows), to_stored) in planned.iter().flatten() {
        let mut others: Vec<Uuid> = rows.iter().map(|(id, _)| *id).collect();
        let source = rekey_source(*to, *to_stored, &mut others, &weights);
        let represented = kind.is_none()
            && rows
                .iter()
                .any(|(id, type_)| *id == source && Some(type_.as_str()) == video);
        let batch = &mut batches[usize::from(!represented)];
        let dirs = if source == *to {
            Vec::new()
        } else {
            let (renamed, dirs) = move_item_folders(
                folders.virtual_paths,
                folders.art_root,
                folders.path_manager,
                (source, *to),
                path,
                *to_stored,
            );
            batch.2.push((*to, renamed));
            dirs
        };
        batch.1.push(ItemRekey {
            from: source,
            to: *to,
            type_name: (*type_name).to_owned(),
            dirs,
            merged: others,
            extra: false,
        });
    }
    let mut made: BTreeSet<Uuid> = BTreeSet::new();
    let mut complete = true;
    for (how, moves, moved) in batches {
        match rekey_rows(db, &moves, how).await {
            Ok(done) => {
                made.extend(done.iter().map(|m| m.to));
                for (to, renamed) in moved {
                    if made.contains(&to) {
                        renamed.commit();
                    } else {
                        renamed.undo();
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    "could not move local versions or stacked parts to their owner's kind; \
                     they stay for the scan, and the repair runs again on the next boot"
                );
                for (_, renamed) in moved {
                    renamed.undo();
                }
                complete = false;
            }
        }
    }
    let mut kept = Vec::with_capacity(pairs.len());
    for (mut pair, plan) in pairs.into_iter().zip(planned) {
        match plan {
            Some(((to, ..), _)) if made.contains(&to) => {
                pair.child.id = guid_to_db(to);
                pair.others.clear();
                pair.rekeyed = true;
                kept.push(pair);
            }
            Some(_) => {}
            None => kept.push(pair),
        }
    }
    Ok((kept, made.len(), complete))
}

/// Whether `pair`'s child is not yet in its owner's shape — what
/// [`place_owned`] writes: the owner as `OwnerId`, its `ParentId` and
/// `TopParentId`, its `IsInMixedFolder` (for a part only one 10.11 stored
/// without a parent, or one the repair just moved: a 12.x part keeps the
/// flag it was created with, `Video.cs:690`), its ancestors; for a local
/// version (`versions`) also the owner as `PrimaryVersionId`, its N-format
/// id as the key, and a `ChildType` 2 link.
async fn place_differs(
    conn: &mut sql::Conn<'_>,
    pair: &OwnedPair,
    versions: bool,
) -> Result<bool, ServiceError> {
    let OwnedPair {
        owner,
        child,
        rekeyed,
        ..
    } = pair;
    let key = simple_key(&owner.id)?;
    let row: bool = sql::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM "BaseItems" c, "BaseItems" o
           WHERE c."Id" = ?1 AND o."Id" = ?2
             AND (c."OwnerId" IS NOT o."Id" OR c."ParentId" IS NOT o."ParentId"
                  OR c."TopParentId" IS NOT o."TopParentId"
                  OR ((?3 OR ?4 OR c."ParentId" IS NULL)
                      AND c."IsInMixedFolder" IS NOT o."IsInMixedFolder")
                  OR (?3 AND (c."PrimaryVersionId" IS NOT o."Id"
                              OR c."PresentationUniqueKey" IS NOT ?5))))"#,
    )
    .bind(&child.id)
    .bind(&owner.id)
    .bind(versions)
    .bind(rekeyed)
    .bind(&key)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    if row || ancestors_differ(conn, &owner.id, &child.id).await? {
        return Ok(true);
    }
    Ok(versions && link_type(conn, &owner.id, &child.id).await? != Some(LOCAL_ALTERNATE_VERSION))
}

/// `id`'s N-format form, a presentation key.
fn simple_key(id: &str) -> Result<String, ServiceError> {
    Uuid::parse_str(id)
        .map(|id| id.as_simple().to_string())
        .map_err(|err| ServiceError::Backend(err.to_string()))
}

/// Gives each pair's child its owner's shape ([`place_differs`]), in one
/// transaction. Local versions come with `copies`, the primaries owed a
/// copy to their versions: each version is linked under its owner (a linked
/// one re-typed, as local beats linked), and an owner a link is written
/// under joins `copies`, stored ([`COPY_KEY`]) in the same transaction —
/// upstream's scan saves it. Returns the number of children changed.
async fn place_owned(
    db: &Database,
    pairs: &[OwnedPair],
    mut copies: Option<&mut BTreeSet<Uuid>>,
) -> Result<usize, ServiceError> {
    let versions = copies.is_some();
    // Reads before it writes: lock first (see `Database::writer`).
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let mut changed = 0usize;
    let mut owed = false;
    for pair in pairs {
        if !place_differs(&mut tx, pair, versions).await? {
            continue;
        }
        let OwnedPair {
            owner,
            child,
            rekeyed,
            ..
        } = pair;
        sql::query(
            r#"UPDATE "BaseItems" SET "OwnerId" = o."Id", "ParentId" = o."ParentId",
                   "TopParentId" = o."TopParentId",
                   "IsInMixedFolder" = CASE WHEN ?3 OR ?4 OR "BaseItems"."ParentId" IS NULL
                                            THEN o."IsInMixedFolder"
                                            ELSE "BaseItems"."IsInMixedFolder" END,
                   "PrimaryVersionId" = CASE WHEN ?3 THEN o."Id"
                                             ELSE "BaseItems"."PrimaryVersionId" END,
                   "PresentationUniqueKey" = CASE WHEN ?3 THEN ?5
                                                  ELSE "BaseItems"."PresentationUniqueKey" END
               FROM (SELECT "Id", "ParentId", "TopParentId", "IsInMixedFolder"
                     FROM "BaseItems" WHERE "Id" = ?2) AS o
               WHERE "BaseItems"."Id" = ?1"#,
        )
        .bind(&child.id)
        .bind(&owner.id)
        .bind(versions)
        .bind(rekeyed)
        .bind(simple_key(&owner.id)?)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if ancestors_differ(&mut tx, &owner.id, &child.id).await? {
            sql::query(r#"DELETE FROM "AncestorIds" WHERE "ItemId" = ?1"#)
                .bind(&child.id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            sql::query(
                r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId")
                   SELECT ?2, "ParentItemId" FROM "AncestorIds" WHERE "ItemId" = ?1"#,
            )
            .bind(&owner.id)
            .bind(&child.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        if let Some(copies) = copies.as_deref_mut()
            && link_local_version(&mut tx, &owner.id, &child.id).await?
        {
            owed |= copies.insert(uuid_of(&owner.id)?);
        }
        changed += 1;
    }
    if let Some(copies) = copies
        && owed
    {
        store_copies(&mut tx, copies).await?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(changed)
}

/// Whether `child`'s ancestors are not `owner`'s.
async fn ancestors_differ(
    conn: &mut sql::Conn<'_>,
    owner: &str,
    child: &str,
) -> Result<bool, ServiceError> {
    let mut of = Vec::with_capacity(2);
    for id in [owner, child] {
        let ancestors: Vec<String> = sql::query_scalar(
            r#"SELECT "ParentItemId" FROM "AncestorIds" WHERE "ItemId" = ?1 ORDER BY 1"#,
        )
        .bind(id)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
        of.push(ancestors);
    }
    Ok(of[0] != of[1])
}

/// The `ChildType` of the link of `child` under `owner`, if any.
async fn link_type(
    conn: &mut sql::Conn<'_>,
    owner: &str,
    child: &str,
) -> Result<Option<i64>, ServiceError> {
    sql::query_scalar(
        r#"SELECT "ChildType" FROM "LinkedChildren" WHERE "ParentId" = ?1 AND "ChildId" = ?2"#,
    )
    .bind(owner)
    .bind(child)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)
}

/// Links `child` under `owner` as a local version (`ChildType` 2): a linked
/// one (3) is re-typed, a missing one appended. Returns whether it wrote.
async fn link_local_version(
    tx: &mut sql::Conn<'_>,
    owner: &str,
    child: &str,
) -> Result<bool, ServiceError> {
    let stored = link_type(tx, owner, child).await?;
    match stored {
        Some(LOCAL_ALTERNATE_VERSION) => Ok(false),
        Some(_) => {
            sql::query(
                r#"UPDATE "LinkedChildren" SET "ChildType" = ?3
                   WHERE "ParentId" = ?1 AND "ChildId" = ?2"#,
            )
            .bind(owner)
            .bind(child)
            .bind(LOCAL_ALTERNATE_VERSION)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            Ok(true)
        }
        None => {
            append_link(tx, owner, child, LOCAL_ALTERNATE_VERSION).await?;
            Ok(true)
        }
    }
}

/// `MergeDuplicateMusicArtists` (12.0): `MusicArtist` rows whose names differ
/// only by case are folded onto one keeper — the one with the most direct
/// children, then ancestor rows, then links, then the oldest — and every
/// reference (`ParentId`, `OwnerId`, `AncestorIds`, `LinkedChildren` both
/// ways, `UserData`, keeper's row winning any collision) is re-pointed before
/// the duplicates are deleted. Case-only means `ToLowerInvariant`: no
/// diacritic folding, no trimming.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn merge_duplicate_music_artists(db: &Database) -> Result<usize, ServiceError> {
    const KEY: &str = "merge_duplicate_music_artists_v12";
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let type_name = stored_type_name(BaseItemKind::MusicArtist).unwrap_or_default();
    let merged = merge_case_duplicates(db, type_name, KeeperRule::Artist).await?;
    done(db, KEY).await?;
    Ok(merged)
}

/// `MergeDuplicatePeople` (12.0): the same fold for `Person` rows (keeper:
/// most user data, then links, then oldest), then the `Peoples` lookup table
/// grouped by `(lower(Name), PersonType)` — the row with the most
/// `PeopleBaseItemMap` entries (tie: lowest `Id`) keeps them, colliding
/// `(ItemId, Role)` map rows are dropped, the rest re-pointed, duplicates deleted.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn merge_duplicate_people(db: &Database) -> Result<usize, ServiceError> {
    const KEY: &str = "merge_duplicate_people_v12";
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    let type_name = stored_type_name(BaseItemKind::Person).unwrap_or_default();
    let mut merged = merge_case_duplicates(db, type_name, KeeperRule::Person).await?;
    merged += merge_peoples_rows(db).await?;
    done(db, KEY).await?;
    Ok(merged)
}

/// Which counts pick the keeper of a duplicate group.
#[derive(Clone, Copy)]
enum KeeperRule {
    /// `ChildCount desc, AncestorCount desc, LinkedCount desc, DateCreated asc`.
    Artist,
    /// `UserDataCount desc, LinkedCount desc, DateCreated asc`.
    Person,
}

/// One candidate of a duplicate group, with the counts the keeper rule reads.
struct Candidate {
    id: String,
    created: Option<String>,
    children: i64,
    ancestors: i64,
    linked: i64,
    user_data: i64,
}

async fn count(tx: &mut sql::Conn<'_>, sql: &'static str, id: &str) -> Result<i64, ServiceError> {
    sql::query_scalar(sql)
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)
}

/// Folds every case-only duplicate group of `type_name` onto its keeper.
/// Returns the number of rows deleted.
async fn merge_case_duplicates(
    db: &Database,
    type_name: &str,
    rule: KeeperRule,
) -> Result<usize, ServiceError> {
    let rows: Vec<(String, String, Option<String>)> = sql::query_as(
        r#"SELECT "Id", "Name", "DateCreated" FROM "BaseItems"
           WHERE "Type" = ?1 AND "Name" IS NOT NULL ORDER BY "Id""#,
    )
    .bind(type_name)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    let mut groups: std::collections::BTreeMap<String, Vec<(String, Option<String>)>> =
        std::collections::BTreeMap::new();
    for (id, name, created) in rows {
        groups
            .entry(name.to_lowercase())
            .or_default()
            .push((id, created));
    }
    // Reads before it writes: lock first (see `Database::writer`).
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let mut deleted = 0usize;
    for members in groups.into_values().filter(|g| g.len() > 1) {
        let mut candidates = Vec::with_capacity(members.len());
        for (id, created) in members {
            candidates.push(Candidate {
                children: count(
                    &mut tx,
                    r#"SELECT COUNT(*) FROM "BaseItems" WHERE "ParentId" = ?1"#,
                    &id,
                )
                .await?,
                ancestors: count(
                    &mut tx,
                    r#"SELECT COUNT(*) FROM "AncestorIds" WHERE "ParentItemId" = ?1"#,
                    &id,
                )
                .await?,
                linked: count(
                    &mut tx,
                    r#"SELECT COUNT(*) FROM "LinkedChildren" WHERE "ParentId" = ?1 OR "ChildId" = ?1"#,
                    &id,
                )
                .await?,
                user_data: count(
                    &mut tx,
                    r#"SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1"#,
                    &id,
                )
                .await?,
                id,
                created,
            });
        }
        // Descending on the counts, ascending on DateCreated (oldest wins).
        candidates.sort_by(|a, b| {
            let key = |c: &Candidate| match rule {
                KeeperRule::Artist => (c.children, c.ancestors, c.linked, 0),
                KeeperRule::Person => (c.user_data, c.linked, 0, 0),
            };
            key(b).cmp(&key(a)).then_with(|| a.created.cmp(&b.created))
        });
        let keeper = candidates[0].id.clone();
        for dup in candidates.iter().skip(1) {
            repoint_references(&mut tx, &dup.id, &keeper).await?;
            sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(&dup.id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            deleted += 1;
        }
    }
    tx.commit().await.map_err(db_err)?;
    Ok(deleted)
}

/// Re-points every reference from `dup` to `keeper`, the keeper's own rows
/// winning any collision (the exact rewrite set of both 12.0 routines).
async fn repoint_references(
    tx: &mut sql::Conn<'_>,
    dup: &str,
    keeper: &str,
) -> Result<(), ServiceError> {
    let statements = [
        r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "ParentId" = ?1"#,
        r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "OwnerId" = ?1"#,
        r#"DELETE FROM "AncestorIds" WHERE "ParentItemId" = ?1
             AND "ItemId" IN (SELECT "ItemId" FROM "AncestorIds" WHERE "ParentItemId" = ?2)"#,
        r#"UPDATE "AncestorIds" SET "ParentItemId" = ?2 WHERE "ParentItemId" = ?1"#,
        r#"DELETE FROM "LinkedChildren" WHERE "ParentId" = ?1
             AND "ChildId" IN (SELECT "ChildId" FROM "LinkedChildren" WHERE "ParentId" = ?2)"#,
        r#"UPDATE "LinkedChildren" SET "ParentId" = ?2,
             "SortOrder" = "SortOrder" + (SELECT COALESCE(MAX("SortOrder"), -1) + 1
                                          FROM "LinkedChildren" WHERE "ParentId" = ?2)
           WHERE "ParentId" = ?1"#,
        r#"DELETE FROM "LinkedChildren" WHERE "ChildId" = ?1
             AND "ParentId" IN (SELECT "ParentId" FROM "LinkedChildren" WHERE "ChildId" = ?2)"#,
        r#"UPDATE "LinkedChildren" SET "ChildId" = ?2 WHERE "ChildId" = ?1"#,
        r#"DELETE FROM "UserData" WHERE "ItemId" = ?1
             AND EXISTS (SELECT 1 FROM "UserData" k WHERE k."ItemId" = ?2
                         AND k."UserId" = "UserData"."UserId"
                         AND k."CustomDataKey" IS "UserData"."CustomDataKey")"#,
        r#"UPDATE "UserData" SET "ItemId" = ?2 WHERE "ItemId" = ?1"#,
    ];
    for sql in statements {
        sql::query(sql)
            .bind(dup)
            .bind(keeper)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// `Peoples` rows grouped by `(lower(Name), PersonType)`: `(Id, map-row count)`.
type PeopleGroups = std::collections::BTreeMap<(String, Option<String>), Vec<(String, i64)>>;

/// `MergePeoplesRowsAsync`: the `Peoples` lookup table, grouped by
/// `(lower(Name), PersonType)`.
async fn merge_peoples_rows(db: &Database) -> Result<usize, ServiceError> {
    let rows: Vec<(String, String, Option<String>, i64)> = sql::query_as(
        r#"SELECT p."Id", p."Name", p."PersonType",
                  (SELECT COUNT(*) FROM "PeopleBaseItemMap" m WHERE m."PeopleId" = p."Id")
           FROM "Peoples" p ORDER BY p."Id""#,
    )
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    let mut groups: PeopleGroups = std::collections::BTreeMap::new();
    for (id, name, person_type, maps) in rows {
        groups
            .entry((name.to_lowercase(), person_type))
            .or_default()
            .push((id, maps));
    }
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let mut deleted = 0usize;
    for mut members in groups.into_values().filter(|g| g.len() > 1) {
        // Most map rows keeps them; tie → lowest Id (the input is Id-ordered).
        members.sort_by_key(|(_, maps)| std::cmp::Reverse(*maps));
        let keeper = members[0].0.clone();
        for (dup, _) in members.iter().skip(1) {
            sql::query(
                r#"DELETE FROM "PeopleBaseItemMap" WHERE "PeopleId" = ?1
                   AND EXISTS (SELECT 1 FROM "PeopleBaseItemMap" k WHERE k."PeopleId" = ?2
                               AND k."ItemId" = "PeopleBaseItemMap"."ItemId"
                               AND k."Role" IS "PeopleBaseItemMap"."Role")"#,
            )
            .bind(dup)
            .bind(&keeper)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            sql::query(r#"UPDATE "PeopleBaseItemMap" SET "PeopleId" = ?2 WHERE "PeopleId" = ?1"#)
                .bind(dup)
                .bind(&keeper)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            sql::query(r#"DELETE FROM "Peoples" WHERE "Id" = ?1"#)
                .bind(dup)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            deleted += 1;
        }
    }
    tx.commit().await.map_err(db_err)?;
    Ok(deleted)
}

/// The `FerrofinMeta` key of [`harmonize_conflicting_user_data`].
const HARMONIZE_KEY: &str = "user_data_harmonized_v122";

/// The extension of the snapshot [`harmonize_conflicting_user_data`] takes:
/// `jellyfin.db` → `jellyfin.db.pre-harmonize`.
const HARMONIZE_SNAPSHOT_EXTENSION: &str = "db.pre-harmonize";

/// The next page of `(ItemId, UserId)` groups whose `UserData` rows disagree,
/// after the keyset `(?2, ?3)`, at most `?4` of them — upstream's `GroupBy`
/// (`20260912120000_HarmonizeConflictingUserData.cs:45-56`). `MIN`/`MAX`
/// skip NULLs as EF's translation does, and `IS NOT` is EF's null-aware `!=`
/// on the nullable date. The placeholder item (`?1`) is detached history,
/// the retention mirror, and never a conflict. Its id has no hex letters, so
/// the comparison holds however a database cases its GUIDs; the group keys
/// are bound back exactly as stored.
///
/// Upstream compares the dates as `DateTime`s; here they are text, written
/// two ways for one instant: EF trims trailing fraction zeros
/// (`2026-05-14 17:35:09.533`, `2023-08-14 00:00:00`), and Ferrofin's
/// `datetime_to_db` wrote seven digits (`… 09.5330000`) until 0050 moved
/// it, and its rows, to EF's form; a previous version still writes them
/// during a rolling update. So each date is padded to the seven-digit form
/// first — exact to the tick (100 ns), which `julianday` (milliseconds) is
/// not, and ordered like the instant. A group that only differs in that way
/// is no conflict.
const CONFLICTING_GROUPS: &str = r#"SELECT "ItemId", "UserId" FROM "UserData"
   WHERE "ItemId" <> ?1
     AND ("ItemId" > ?2 OR ("ItemId" = ?2 AND "UserId" > ?3))
   GROUP BY "ItemId", "UserId"
   HAVING COUNT(*) > 1
      AND (MIN("PlaybackPositionTicks") <> MAX("PlaybackPositionTicks")
        OR MIN("PlayCount") <> MAX("PlayCount")
        OR MIN("Played") <> MAX("Played")
        OR MIN("IsFavorite") <> MAX("IsFavorite")
        OR MIN(CASE WHEN instr("LastPlayedDate", '.') = 0 THEN "LastPlayedDate" || '.0000000'
                    ELSE substr("LastPlayedDate" || '0000000', 1, 27) END)
           IS NOT
           MAX(CASE WHEN instr("LastPlayedDate", '.') = 0 THEN "LastPlayedDate" || '.0000000'
                    ELSE substr("LastPlayedDate" || '0000000', 1, 27) END))
   ORDER BY "ItemId", "UserId"
   LIMIT ?4"#;

/// The port of Jellyfin 12.2's `HarmonizeConflictingUserData`
/// (`Jellyfin.Server/Migrations/Routines/20260912120000_HarmonizeConflictingUserData.cs:40-129`):
/// when one item holds several `UserData` rows for a user (one per
/// `CustomDataKey`, often fossils of earlier incarnations of the same item)
/// and they disagree, every row takes the values of the most recent play.
///
/// - The winner is the row with the latest `LastPlayedDate` (NULL last), then
///   the highest `PlayCount`, then the highest `PlaybackPositionTicks`
///   (upstream's order, `:98-102`), then — Ferrofin's tiebreak, where upstream
///   keeps whichever row the database returned first — the lowest
///   `CustomDataKey`.
/// - The other rows of the group get exactly its `AudioStreamIndex`,
///   `IsFavorite`, `LastPlayedDate`, `Likes`, `PlaybackPositionTicks`,
///   `PlayCount`, `Played`, `Rating` and `SubtitleStreamIndex` (`:108-119`).
///   The date is copied as the winner's stored text, not re-formatted, so a
///   harmonized group agrees byte for byte. `CustomDataKey` and
///   `RetentionDate` stay.
/// - Rows on the placeholder item are detached history (the retention
///   mirror) and are never touched, nor are the `FerrofinUserDataRetention*`
///   snapshot tables: retention recovers from both.
///
/// With no conflict it only marks itself done. Otherwise a file-backed
/// database is first copied once to `<db>.pre-harmonize` (owner decision D5;
/// upstream backs up before the routine unconditionally). The groups are then
/// harmonized in keyset order, `REPAIR_PARTITION` groups per write
/// transaction (upstream: 500 per `SaveChanges`). The `FerrofinMeta` key is
/// set only after the last partition, so a boot that dies mid-way finishes on
/// the next one; the groups already harmonized no longer conflict and drop
/// out of the query.
///
/// This is a one-time pass, like upstream's routine. Later disagreement is
/// settled where it arises. Every save brings the user's rows of the item
/// into agreement, as upstream's `SaveUserData` does
/// (`FerrofinUserDataManager::mutate_row`). The scanner's and the runtime's
/// folds (`rekey_items`, `merge_one`), and the boot repair that folds after
/// [`run_all`] (`run_rehome_local_versions`, through `rekey_rows`; the other
/// re-keying repairs only move items, which leaves their rows as they were),
/// resolve history per key and then bring each user's rows of the kept item
/// into agreement with the row its DTO reads (`agree_user_data`). That
/// follows the item's key order, not this routine's most recent play, so an
/// explicit unplay under the read key stands.
///
/// Returns the number of rows updated, and logs one summary when it
/// changed something.
///
/// # Errors
/// Returns [`ServiceError`] if a query, the snapshot or the marker write
/// fails.
pub async fn harmonize_conflicting_user_data(db: &Database) -> Result<usize, ServiceError> {
    harmonize_in_partitions(db, REPAIR_PARTITION).await
}

/// [`harmonize_conflicting_user_data`] with `partition` groups per
/// transaction.
async fn harmonize_in_partitions(db: &Database, partition: i64) -> Result<usize, ServiceError> {
    if !once_on_sqlite(db, HARMONIZE_KEY).await? {
        return Ok(0);
    }
    let mut groups = conflicting_groups(db, ("", ""), partition).await?;
    if groups.is_empty() {
        done(db, HARMONIZE_KEY).await?;
        return Ok(0);
    }
    if let Some(backup) = db.snapshot_once(HARMONIZE_SNAPSHOT_EXTENSION).await? {
        tracing::info!(
            backup = %backup.display(),
            "database snapshot taken before harmonizing conflicting user data"
        );
    }
    let page = usize::try_from(partition).unwrap_or(usize::MAX);
    let (mut rows, mut harmonized) = (0usize, 0usize);
    loop {
        rows += harmonize_groups(db, &groups).await?;
        harmonized += groups.len();
        tracing::debug!(
            groups = harmonized,
            rows,
            "harmonized a partition of conflicting user data"
        );
        let (Some((item, user)), true) = (groups.last(), groups.len() == page) else {
            break;
        };
        groups = conflicting_groups(db, (item, user), partition).await?;
        if groups.is_empty() {
            break;
        }
    }
    done(db, HARMONIZE_KEY).await?;
    tracing::info!(
        rows,
        groups = harmonized,
        "repaired conflicting user data so every row of an item agrees"
    );
    Ok(rows)
}

/// The next `limit` conflicting groups after `after` ([`CONFLICTING_GROUPS`]).
async fn conflicting_groups(
    db: &Database,
    after: (&str, &str),
    limit: i64,
) -> Result<Vec<(String, String)>, ServiceError> {
    sql::query_as(CONFLICTING_GROUPS)
        .bind(PLACEHOLDER_ID)
        .bind(after.0)
        .bind(after.1)
        .bind(limit)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// Harmonizes one partition of groups in one write transaction. Returns the
/// rows updated: every row of a group but its winner.
async fn harmonize_groups(
    db: &Database,
    groups: &[(String, String)],
) -> Result<usize, ServiceError> {
    // Reads before it writes: lock first (see `Database::writer`).
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let mut updated = 0u64;
    for (item, user) in groups {
        let rows: Vec<UserDataEntity> =
            sql::query_as(r#"SELECT * FROM "UserData" WHERE "ItemId" = ?1 AND "UserId" = ?2"#)
                .bind(item)
                .bind(user)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;
        let Some(winner) = rows.iter().max_by(|a, b| winner_order(a, b)) else {
            continue;
        };
        // The date as the winner stores it: a re-format would change EF's
        // trimmed text and leave the group differing as text.
        updated += sql::query(
            r#"UPDATE "UserData" SET
                 "AudioStreamIndex" = ?1, "IsFavorite" = ?2,
                 "LastPlayedDate" = (
                   SELECT w."LastPlayedDate" FROM "UserData" w
                   WHERE w."ItemId" = ?9 AND w."UserId" = ?10 AND w."CustomDataKey" = ?11),
                 "Likes" = ?3, "PlaybackPositionTicks" = ?4, "PlayCount" = ?5,
                 "Played" = ?6, "Rating" = ?7, "SubtitleStreamIndex" = ?8
               WHERE "ItemId" = ?9 AND "UserId" = ?10 AND "CustomDataKey" <> ?11"#,
        )
        .bind(winner.audio_stream_index)
        .bind(winner.is_favorite)
        .bind(winner.likes)
        .bind(winner.playback_position_ticks)
        .bind(winner.play_count)
        .bind(winner.played)
        .bind(winner.rating)
        .bind(winner.subtitle_stream_index)
        .bind(item)
        .bind(user)
        .bind(&winner.custom_data_key)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
    }
    tx.commit().await.map_err(db_err)?;
    Ok(usize::try_from(updated).unwrap_or(usize::MAX))
}

/// The harmonize winner rule as an ordering, greatest wins: `LastPlayedDate`
/// (a NULL date is the least), then `PlayCount`, then
/// `PlaybackPositionTicks`, then the *lower* `CustomDataKey` — unique within
/// a group, so exactly one row wins.
fn winner_order(a: &UserDataEntity, b: &UserDataEntity) -> std::cmp::Ordering {
    a.last_played_date
        .cmp(&b.last_played_date)
        .then(a.play_count.cmp(&b.play_count))
        .then(a.playback_position_ticks.cmp(&b.playback_position_ticks))
        .then_with(|| b.custom_data_key.cmp(&a.custom_data_key))
}

#[cfg(test)]
mod tests {
    use ferrofin_db::store::{guid_to_db, opt_datetime_to_db};
    use ferrofin_model::data::BaseItemKind;
    use uuid::Uuid;

    use super::*;
    use crate::test_support::{
        seed_folder_item, seed_item, seed_named_item, seed_provider_id, seed_user, seed_user_data,
        test_db,
    };

    /// No data or metadata directory: the re-key repairs' stored forms are the resolved ones.
    static NO_PATHS: std::sync::LazyLock<VirtualPathExpander> =
        std::sync::LazyLock::new(VirtualPathExpander::identity);

    /// The id of the row of `type_suffix` named `name`.
    async fn row_id(db: &Database, type_suffix: &str, name: &str) -> Option<String> {
        sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItems" WHERE "Type" LIKE '%.' || ?1 AND "Name" = ?2"#,
        )
        .bind(type_suffix)
        .bind(name)
        .fetch_optional(db.pool())
        .await
        .expect("row")
    }

    /// gl-1597: the genre, music genre and studio rows an earlier Ferrofin
    /// wrote under its own ids move to the ids Jellyfin derives, a user's
    /// favourite and the generated art folder with them. A row that already
    /// carries another id (Jellyfin's, on an adopted database) stays, and a
    /// second boot moves nothing.
    #[tokio::test]
    async fn by_name_rows_move_to_the_ids_jellyfin_derives() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let db = test_db().await;
        let art = tempfile::tempdir().expect("art root");
        let (movie, song, user) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        crate::test_support::seed_item(&db, movie, BaseItemKind::Movie).await;
        crate::test_support::seed_item(&db, song, BaseItemKind::Audio).await;
        crate::test_support::seed_user(&db, user).await;
        // As an earlier version wrote them: no identity wired.
        let old = crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone());
        old.save_item_values(
            movie,
            &[(2, "Adventure".to_owned()), (3, "Pixar".to_owned())],
        )
        .await
        .expect("movie values");
        old.save_item_values(song, &[(2, "Ambient".to_owned())])
            .await
            .expect("song values");
        let old_genre = row_id(&db, "Genre", "Adventure").await.expect("old genre");
        sql::query(
            r#"INSERT INTO "UserData" ("ItemId","UserId","CustomDataKey","IsFavorite","Played",
                                       "PlayCount","PlaybackPositionTicks")
               VALUES (?1, ?2, lower(?1), 1, 0, 0, 0)"#,
        )
        .bind(&old_genre)
        .bind(guid_to_db(user))
        .execute(db.writer())
        .await
        .expect("favourite");
        let old_art = crate::dynamic_images::own_art_dir(
            art.path(),
            Uuid::parse_str(&old_genre).expect("guid"),
        );
        std::fs::create_dir_all(&old_art).expect("art dir");
        std::fs::write(old_art.join("primary.jpg"), b"collage").expect("collage");
        // An adopted Jellyfin row: neither its value id nor a name-derived one.
        let adopted = Uuid::from_u128(0x0AD0_97ED);
        crate::test_support::seed_named_item(&db, adopted, BaseItemKind::Genre, "Drama").await;

        let identity = crate::test_support::by_name_identity();
        let moved = rekey_by_name_rows(&db, &identity, &NO_PATHS, Some(art.path()), None)
            .await
            .expect("repair");
        assert_eq!(moved, 3);
        let derived = |kind, name| identity.id(kind, name).map(guid_to_db);
        let genre = derived(BaseItemKind::Genre, "Adventure").expect("derived");
        assert_eq!(
            row_id(&db, "Genre", "Adventure").await.as_deref(),
            Some(genre.as_str())
        );
        assert_eq!(
            row_id(&db, "Studio", "Pixar").await,
            derived(BaseItemKind::Studio, "Pixar")
        );
        assert_eq!(
            row_id(&db, "MusicGenre", "Ambient").await,
            derived(BaseItemKind::MusicGenre, "Ambient")
        );
        assert_eq!(
            row_id(&db, "Genre", "Drama").await,
            Some(guid_to_db(adopted)),
            "an adopted row keeps Jellyfin's id"
        );
        let favourite: Option<bool> = sql::query_scalar(
            r#"SELECT "IsFavorite" FROM "UserData" WHERE "ItemId" = ?1 AND "UserId" = ?2"#,
        )
        .bind(&genre)
        .bind(guid_to_db(user))
        .fetch_optional(db.pool())
        .await
        .expect("favourite");
        assert_eq!(favourite, Some(true), "the favourite moved with the genre");
        let new_art =
            crate::dynamic_images::own_art_dir(art.path(), Uuid::parse_str(&genre).expect("guid"));
        assert!(
            new_art.join("primary.jpg").is_file(),
            "the art folder moved"
        );
        assert!(!old_art.exists());
        assert_eq!(
            rekey_by_name_rows(&db, &identity, &NO_PATHS, Some(art.path()), None)
                .await
                .expect("again"),
            0
        );
    }

    /// gl-1597: a Ferrofin row whose derived id another row already holds
    /// keeps its id; nothing is folded or deleted.
    #[tokio::test]
    async fn a_by_name_row_whose_derived_id_is_taken_stays() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let db = test_db().await;
        let movie = Uuid::new_v4();
        crate::test_support::seed_item(&db, movie, BaseItemKind::Movie).await;
        let old = crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone());
        old.save_item_values(movie, &[(2, "Adventure".to_owned())])
            .await
            .expect("values");
        let identity = crate::test_support::by_name_identity();
        let taken = identity
            .id(BaseItemKind::Genre, "Adventure")
            .expect("derived");
        // Another genre, under another name, already at that id.
        crate::test_support::seed_named_item(&db, taken, BaseItemKind::Genre, "Other").await;
        let before = row_id(&db, "Genre", "Adventure").await;
        assert_eq!(
            rekey_by_name_rows(&db, &identity, &NO_PATHS, None, None)
                .await
                .expect("repair"),
            0
        );
        assert_eq!(row_id(&db, "Genre", "Adventure").await, before);
        assert_eq!(row_id(&db, "Genre", "Other").await, Some(guid_to_db(taken)));
    }

    #[tokio::test]
    async fn child_parent_names_are_synced_once() {
        let db = test_db().await;
        let (series, season, episode) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_named_item(&db, series, BaseItemKind::Series, "Show").await;
        seed_named_item(&db, season, BaseItemKind::Season, "Season 1").await;
        seed_named_item(&db, episode, BaseItemKind::Episode, "Pilot").await;
        for (id, series_name, season_id, season_name) in [
            (season, "Show 2026", None, None),
            (
                episode,
                "Show 2026",
                Some(guid_to_db(season)),
                Some("Season One"),
            ),
        ] {
            sql::query(
                r#"UPDATE "BaseItems" SET "SeriesId" = ?2, "SeriesName" = ?3,
                       "SeasonId" = ?4, "SeasonName" = ?5 WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(guid_to_db(series))
            .bind(series_name)
            .bind(season_id)
            .bind(season_name)
            .execute(db.writer())
            .await
            .expect("child");
        }
        let names = |id: Uuid| {
            let db = db.clone();
            async move {
                sql::query_as::<(Option<String>, Option<String>, Option<String>)>(
                    r#"SELECT "SeriesName", "SeasonName", "DateLastSaved" FROM "BaseItems" WHERE "Id" = ?1"#,
                )
                .bind(guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row")
            }
        };

        assert_eq!(sync_child_parent_names(&db).await.expect("sync"), 3);
        let (series_name, season_name, saved) = names(episode).await;
        assert_eq!(series_name.as_deref(), Some("Show"));
        assert_eq!(season_name.as_deref(), Some("Season 1"));
        assert!(saved.is_some(), "a synced row is re-stamped");
        assert_eq!(names(season).await.0.as_deref(), Some("Show"));
        assert_eq!(names(series).await.0, None, "a series has no SeriesName");

        // Once per database.
        sql::query(r#"UPDATE "BaseItems" SET "SeriesName" = 'Stale' WHERE "Id" = ?1"#)
            .bind(guid_to_db(episode))
            .execute(db.writer())
            .await
            .expect("stale again");
        assert_eq!(sync_child_parent_names(&db).await.expect("again"), 0);
    }

    async fn set_path(db: &Database, id: Uuid, path: &str) {
        sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(path)
            .execute(db.writer())
            .await
            .expect("path");
    }

    async fn set_data(db: &Database, id: Uuid, data: &str) {
        sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(data)
            .execute(db.writer())
            .await
            .expect("data");
    }

    async fn exists(db: &Database, id: Uuid) -> bool {
        sql::query_scalar::<i64>(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("count")
            > 0
    }

    async fn owner_of(db: &Database, id: Uuid) -> Option<String> {
        sql::query_scalar(r#"SELECT "OwnerId" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("owner")
    }

    async fn links(db: &Database) -> Vec<(String, String, i64, i64)> {
        sql::query_as(
            r#"SELECT "ParentId", "ChildId", "ChildType", "SortOrder" FROM "LinkedChildren"
               ORDER BY "ParentId", "SortOrder""#,
        )
        .fetch_all(db.pool())
        .await
        .expect("links")
    }

    /// Every 10.11.x generation keeps membership only in `Data` JSON, so the
    /// one-shot import runs for 10.11.11 exactly as for 10.11.8 (the live
    /// 10.11.11 fixture lost all 395 playlist rows when only the exact
    /// "10.11.8" name was accepted).
    #[rstest::rstest]
    #[case("10.11.8")]
    #[case("10.11.11")]
    #[tokio::test]
    async fn membership_is_imported_once_for_a_new_10_11_adoption(#[case] generation: &str) {
        let db = test_db().await;
        db.record_adoption(generation).await.expect("record");
        let (playlist, a, b, primary, alt) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_named_item(&db, playlist, BaseItemKind::Playlist, "P").await;
        for id in [a, b, primary, alt] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        set_path(&db, b, "/m/b.mkv").await;
        set_path(&db, alt, "/m/alt.mkv").await;
        // A 10.11.8 playlist blob: one child by id, one by path, a duplicate.
        set_data(
            &db,
            playlist,
            &format!(
                r#"{{"LinkedChildren":[{{"Type":"Manual","ItemId":"{}"}},{{"Type":"Manual","Path":"/m/b.mkv"}},{{"Type":"Manual","ItemId":"{}"}}]}}"#,
                a.simple(),
                a.simple()
            ),
        )
        .await;
        // A 10.11.8 video blob: a linked alternate version by id and a local one by path.
        set_data(
            &db,
            primary,
            &format!(
                r#"{{"LocalAlternateVersions":["/m/alt.mkv"],"LinkedAlternateVersions":[{{"Type":"Manual","ItemId":"{}"}}]}}"#,
                b.simple()
            ),
        )
        .await;

        let written = import_membership_once(&db, &VirtualPathExpander::identity())
            .await
            .expect("import");
        assert_eq!(written, 5);
        assert_eq!(
            links(&db)
                .await
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
            vec![
                (guid_to_db(playlist), guid_to_db(a), 0, 0),
                (guid_to_db(playlist), guid_to_db(b), 0, 1),
                (guid_to_db(playlist), guid_to_db(a), 0, 2),
                (guid_to_db(primary), guid_to_db(alt), 2, 0),
                (guid_to_db(primary), guid_to_db(b), 3, 1),
            ]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
        );
        assert!(
            db.adoption_state()
                .await
                .expect("state")
                .expect("record")
                .membership_import_done
        );
        // A second boot changes nothing, even after the table is emptied.
        sql::query(r#"DELETE FROM "LinkedChildren""#)
            .execute(db.writer())
            .await
            .expect("empty");
        assert_eq!(
            import_membership_once(&db, &VirtualPathExpander::identity())
                .await
                .expect("again"),
            0
        );
        let found = links(&db).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// A playlist folder's `playlist.xml` as 10.11 writes it, listing `paths`.
    fn write_playlist_xml(folder: &Path, paths: &[&str]) {
        let items = paths
            .iter()
            .map(|p| format!("    <PlaylistItem>\n      <Path>{p}</Path>\n    </PlaylistItem>\n"))
            .collect::<Vec<_>>()
            .concat();
        std::fs::create_dir_all(folder).expect("folder");
        std::fs::write(
            folder.join("playlist.xml"),
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n<Item>\n  \
                 <LocalTitle>Mix</LocalTitle>\n  <PlaylistItems>\n{items}  </PlaylistItems>\n  \
                 <PlaylistMediaType>Video</PlaylistMediaType>\n</Item>\n"
            ),
        )
        .expect("playlist.xml");
    }

    /// A 10.11 playlist at `%AppDataPath%/playlists/<name>` whose `Data`
    /// lists `children` (`None`: no `LinkedChildren` key).
    async fn seed_10_11_playlist(db: &Database, name: &str, children: Option<&[Uuid]>) -> Uuid {
        let id = Uuid::new_v4();
        seed_folder_item(db, id, BaseItemKind::Playlist, name, None).await;
        set_path(db, id, &format!("%AppDataPath%/playlists/{name}")).await;
        let entries: Vec<String> = children
            .unwrap_or_default()
            .iter()
            .map(|c| format!(r#"{{"Type":"Manual","ItemId":"{}"}}"#, c.simple()))
            .collect();
        let data = match children {
            Some(_) => format!(r#"{{"LinkedChildren":[{}]}}"#, entries.join(",")),
            None => "{}".to_owned(),
        };
        set_data(db, id, &data).await;
        id
    }

    /// gl-1648, 12.0's `RestorePlaylistChildrenFromMetadata`: on the boot that
    /// imports a 10.11 database's membership, a playlist left with no rows
    /// (its `Data` empty, unresolvable or keyless) takes a `Manual` row per
    /// `playlist.xml` path that is exactly an item's, in file order (a repeat
    /// kept, an unknown path skipped; a malformed file gives the entries
    /// before its error). A playlist that still has rows, has no file, lists
    /// nothing or is a playlist file keeps what it has; and it runs once.
    #[tokio::test]
    async fn an_empty_10_11_playlist_is_restored_from_its_playlist_xml() {
        let db = test_db().await;
        db.record_adoption("10.11.8").await.expect("record");
        let root = tempfile::tempdir().expect("program data");
        let lists = root.path().join("data/playlists");
        let paths = VirtualPathExpander::from_paths(std::sync::Arc::new(
            crate::FerrofinServerApplicationPaths::new(
                root.path(),
                "/pd/log",
                "/pd/c",
                "/pd/k",
                "/pd/w",
            ),
        ));
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for (id, path) in [(a, "/m/a.mkv"), (b, "/m/b.mkv"), (c, "/m/c.mkv")] {
            seed_item(&db, id, BaseItemKind::Movie).await;
            set_path(&db, id, path).await;
        }
        // Its one `Data` entry names an item that is gone: the import drops it.
        let emptied = seed_10_11_playlist(&db, "Emptied", Some(&[Uuid::new_v4()])).await;
        write_playlist_xml(
            &lists.join("Emptied"),
            &["/m/a.mkv", "/m/gone.mkv", " /m/b.mkv ", "/m/a.mkv"],
        );
        // No `LinkedChildren` key at all: no rows either.
        let keyless = seed_10_11_playlist(&db, "Keyless", None).await;
        write_playlist_xml(&lists.join("Keyless"), &["/m/c.mkv"]);
        // Rows from `Data`: neither restored nor, listing no more, counted.
        let short = seed_10_11_playlist(&db, "Short", Some(&[c])).await;
        write_playlist_xml(&lists.join("Short"), &["/m/c.mkv", "/m/a.mkv"]);
        let even = seed_10_11_playlist(&db, "Even", Some(&[b])).await;
        write_playlist_xml(&lists.join("Even"), &["/m/c.mkv"]);
        let no_file = seed_10_11_playlist(&db, "No File", Some(&[])).await;
        std::fs::create_dir_all(lists.join("No File")).expect("folder");
        let blank = seed_10_11_playlist(&db, "Blank", Some(&[])).await;
        write_playlist_xml(&lists.join("Blank"), &["  "]);
        // Malformed after its first entry: that entry is restored.
        let broken = seed_10_11_playlist(&db, "Broken", Some(&[])).await;
        std::fs::create_dir_all(lists.join("Broken")).expect("folder");
        std::fs::write(
            lists.join("Broken/playlist.xml"),
            "<Item><PlaylistItems><PlaylistItem><Path>/m/c.mkv</Path></PlaylistItem>\
             <PlaylistItem a=></PlaylistItem></PlaylistItems></Item>",
        )
        .expect("xml");
        // A playlist file: the scan's.
        let m3u = seed_10_11_playlist(&db, "Road.m3u", Some(&[])).await;
        std::fs::write(lists.join("Road.m3u"), "/m/a.mkv\n").expect("m3u");

        import_membership_once(&db, &paths).await.expect("import");
        assert_eq!(
            restore_playlist_children_once(&db, &paths)
                .await
                .expect("restore"),
            RestoredPlaylists {
                playlists: 3,
                entries: 5,
                unresolved: 1,
                short: 1,
                unreadable: 1,
            }
        );

        let g = guid_to_db;
        assert_eq!(
            links(&db)
                .await
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
            [
                (g(emptied), g(a), 0, 0),
                (g(emptied), g(b), 0, 1),
                (g(emptied), g(a), 0, 2),
                (g(keyless), g(c), 0, 0),
                (g(short), g(c), 0, 0),
                (g(even), g(b), 0, 0),
                (g(broken), g(c), 0, 0),
            ]
            .into_iter()
            .collect()
        );
        // Once: emptied again, it stays empty.
        sql::query(r#"DELETE FROM "LinkedChildren" WHERE "ParentId" = ?1"#)
            .bind(g(keyless))
            .execute(db.writer())
            .await
            .expect("emptied");
        assert_eq!(
            restore_playlist_children_once(&db, &paths)
                .await
                .expect("again"),
            RestoredPlaylists::default()
        );
        for untouched in [no_file, blank, m3u] {
            assert!(
                links(&db).await.iter().all(|l| l.0 != g(untouched)),
                "{untouched}"
            );
        }
    }

    /// `ReadEntryPaths`: the first `<Path>` after each `<PlaylistItem>`,
    /// wherever it sits, trimmed, blanks left out.
    #[rstest::rstest]
    #[case::one_path_per_entry(
        "<Item><PlaylistItems><PlaylistItem><Path> /a </Path><Path>/b</Path></PlaylistItem>\
         <PlaylistItem><ItemId>x</ItemId></PlaylistItem></PlaylistItems></Item>",
        &["/a"],
        true
    )]
    #[case::outside_playlist_items(
        "<Item><Path>/x</Path><PlaylistItem><Path>/a</Path></PlaylistItem></Item>",
        &["/a"],
        true
    )]
    #[case::blank_skipped(
        "<Item><PlaylistItem><Path>  </Path></PlaylistItem><PlaylistItem><Path/></PlaylistItem>\
         <PlaylistItem><Path>/b</Path></PlaylistItem></Item>",
        &["/b"],
        true
    )]
    #[case::entities_unescaped(
        "<Item><PlaylistItem><Path>/m/Tom &amp; Jerry.mkv</Path></PlaylistItem></Item>",
        &["/m/Tom & Jerry.mkv"],
        true
    )]
    #[case::up_to_a_bad_attribute(
        "<Item><PlaylistItems><PlaylistItem><Path>/a</Path></PlaylistItem><PlaylistItem x=>\
         </PlaylistItem></PlaylistItems></Item>",
        &["/a"],
        false
    )]
    #[case::truncated_in_a_tag(
        "<Item><PlaylistItems><PlaylistItem><Path>/a</Path></PlaylistItem><PlaylistItem><Pa",
        &["/a"],
        false
    )]
    #[case::doctype_prohibited(
        "<!DOCTYPE Item><Item><PlaylistItem><Path>/a</Path></PlaylistItem></Item>",
        &[],
        false
    )]
    #[case::undefined_entity(
        "<Item><PlaylistItem><Path>/a</Path></PlaylistItem><Title>&nbsp;</Title>\
         <PlaylistItem><Path>/b</Path></PlaylistItem></Item>",
        &["/a"],
        false
    )]
    #[case::no_root("", &[], false)]
    #[case::truncated_after_a_tag("<Item><PlaylistItem><Path>/a</Path></PlaylistItem>", &["/a"], false)]
    fn playlist_xml_entries_read_like_upstream(
        #[case] xml: &str,
        #[case] expected: &[&str],
        #[case] clean: bool,
    ) {
        assert_eq!(
            playlist_entry_paths(xml),
            (expected.iter().map(|p| (*p).to_owned()).collect(), clean)
        );
    }

    /// Upstream runs the routine once, in the pass that imports a 10.11
    /// database. A 12.x adoption ran it in Jellyfin, a database adopted from
    /// 10.11 by an earlier Ferrofin has been edited here since (its
    /// `playlist.xml` is the stale one Jellyfin left), and a Ferrofin
    /// database never had `Data` membership to lose: none is restored.
    #[rstest::rstest]
    #[case::not_adopted(None, false)]
    #[case::adopted_from_12(Some("12.0.0"), false)]
    #[case::imported_by_an_earlier_boot(Some("10.11.8"), true)]
    #[tokio::test]
    async fn no_playlist_is_restored_outside_a_new_10_11_import(
        #[case] generation: Option<&str>,
        #[case] imported: bool,
    ) {
        let db = test_db().await;
        if let Some(generation) = generation {
            db.record_adoption(generation).await.expect("record");
        }
        if imported {
            sql::query(r#"UPDATE "FerrofinAdoption" SET "MembershipImportDone" = 1"#)
                .execute(db.writer())
                .await
                .expect("imported");
        }
        let root = tempfile::tempdir().expect("program data");
        let paths = VirtualPathExpander::from_paths(std::sync::Arc::new(
            crate::FerrofinServerApplicationPaths::new(
                root.path(),
                "/pd/log",
                "/pd/c",
                "/pd/k",
                "/pd/w",
            ),
        ));
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        set_path(&db, item, "/m/a.mkv").await;
        seed_10_11_playlist(&db, "Emptied", Some(&[])).await;
        write_playlist_xml(&root.path().join("data/playlists/Emptied"), &["/m/a.mkv"]);

        run_all(&db, &paths).await.expect("repairs");

        let found = links(&db).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// Upstream restores after `FixIncorrectOwnerIdRelationships` folds the
    /// items sharing a path, so an entry whose path two rows held lands on the
    /// keeper (the newest), not on the first row, which the fold deletes with
    /// its playlist entries.
    #[tokio::test]
    async fn a_restored_entry_lands_on_the_row_the_duplicate_path_fold_keeps() {
        let db = test_db().await;
        db.record_adoption("10.11.8").await.expect("record");
        let root = tempfile::tempdir().expect("program data");
        let paths = VirtualPathExpander::from_paths(std::sync::Arc::new(
            crate::FerrofinServerApplicationPaths::new(
                root.path(),
                "/pd/log",
                "/pd/c",
                "/pd/k",
                "/pd/w",
            ),
        ));
        let (older, newer) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, created) in [
            (older, "2025-01-01 00:00:00"),
            (newer, "2026-01-01 00:00:00"),
        ] {
            seed_item(&db, id, BaseItemKind::Movie).await;
            set_path(&db, id, "/m/dup.mkv").await;
            sql::query(r#"UPDATE "BaseItems" SET "DateCreated" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(created)
                .execute(db.writer())
                .await
                .expect("created");
        }
        let playlist = seed_10_11_playlist(&db, "Dup", Some(&[])).await;
        write_playlist_xml(&root.path().join("data/playlists/Dup"), &["/m/dup.mkv"]);

        run_all(&db, &paths).await.expect("repairs");

        assert!(!exists(&db, older).await, "the fold keeps the newest row");
        assert_eq!(
            links(&db).await,
            [(guid_to_db(playlist), guid_to_db(newer), 0, 0)]
        );
    }

    /// `MigrateLinkedChildren.ResolveChildId`: a cached `ItemId` counts only
    /// while its row exists, then the exact path, a path relative to the
    /// container's expanded folder, and `LibraryItemId`. An entry that
    /// resolves to nothing is dropped and the import (the first boot of an
    /// adopted 10.11 database) still completes.
    #[rstest::rstest]
    #[case::stale_id_falls_back_to_the_path(r#""ItemId":"{stale}","Path":"/pd/m/live.mkv""#, true)]
    #[case::stale_id_and_dead_path_is_dropped(
        r#""ItemId":"{stale}","Path":"/pd/m/gone.mkv""#,
        false
    )]
    #[case::library_item_id(r#""LibraryItemId":"{live}""#, true)]
    #[case::stale_library_item_id_is_dropped(r#""LibraryItemId":"{stale}""#, false)]
    #[case::path_relative_to_the_container(r#""Path":"../../../m/live.mkv""#, true)]
    #[case::live_id_wins(r#""ItemId":"{live}","Path":"/pd/m/gone.mkv""#, true)]
    #[tokio::test]
    async fn a_10_11_linked_child_resolves_like_upstream(
        #[case] entry: &str,
        #[case] resolves: bool,
    ) {
        let db = test_db().await;
        db.record_adoption("10.11.8").await.expect("record");
        let (boxset, live) = (Uuid::new_v4(), Uuid::new_v4());
        seed_folder_item(&db, boxset, BaseItemKind::BoxSet, "Set", None).await;
        set_path(&db, boxset, "%AppDataPath%/collections/Set [boxset]").await;
        seed_item(&db, live, BaseItemKind::Movie).await;
        set_path(&db, live, "/pd/m/live.mkv").await;
        let entry = entry
            .replace("{stale}", &Uuid::new_v4().simple().to_string())
            .replace("{live}", &live.simple().to_string());
        set_data(
            &db,
            boxset,
            &format!(r#"{{"LinkedChildren":[{{"Type":"Manual",{entry}}}]}}"#),
        )
        .await;
        let paths = VirtualPathExpander::from_paths(std::sync::Arc::new(
            crate::FerrofinServerApplicationPaths::new("/pd", "/pd/log", "/pd/c", "/pd/k", "/pd/w"),
        ));

        let written = import_membership_once(&db, &paths).await.expect("import");

        let expected = if resolves {
            vec![(guid_to_db(boxset), guid_to_db(live), 0, 0)]
        } else {
            vec![]
        };
        assert_eq!(written, expected.len());
        assert_eq!(links(&db).await, expected);
        assert!(
            db.adoption_state()
                .await
                .expect("state")
                .expect("record")
                .membership_import_done
        );
    }

    /// gl-1581: Jellyfin stores a child under its data directory (a
    /// recording) as `%AppDataPath%/…`, and `FindByPath` reverses the entry's
    /// resolved path before the comparison, so the entry resolves.
    #[tokio::test]
    async fn a_10_11_linked_child_stored_tokenised_resolves_by_its_resolved_path() {
        let db = test_db().await;
        db.record_adoption("10.11.8").await.expect("record");
        let (boxset, recording) = (Uuid::new_v4(), Uuid::new_v4());
        seed_folder_item(&db, boxset, BaseItemKind::BoxSet, "Set", None).await;
        seed_item(&db, recording, BaseItemKind::Movie).await;
        set_path(&db, recording, "%AppDataPath%/livetv/recordings/R/R.ts").await;
        set_data(
            &db,
            boxset,
            r#"{"LinkedChildren":[{"Type":"Manual","Path":"/pd/data/livetv/recordings/R/R.ts"}]}"#,
        )
        .await;
        let paths = VirtualPathExpander::from_paths(std::sync::Arc::new(
            crate::FerrofinServerApplicationPaths::new("/pd", "/pd/log", "/pd/c", "/pd/k", "/pd/w"),
        ));

        assert_eq!(
            import_membership_once(&db, &paths).await.expect("import"),
            1
        );
        assert_eq!(
            links(&db).await,
            vec![(guid_to_db(boxset), guid_to_db(recording), 0, 0)]
        );
    }

    /// Only a playlist keeps a repeated child; a box set keeps one row per
    /// child, a `LinkedAlternateVersion` entry over a `Manual` one, each at
    /// the ordinal it resolved at.
    #[tokio::test]
    async fn a_box_set_keeps_one_row_per_child() {
        let db = test_db().await;
        db.record_adoption("10.11.8").await.expect("record");
        let (boxset, a, b) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_folder_item(&db, boxset, BaseItemKind::BoxSet, "Set", None).await;
        for id in [a, b] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        let (a_id, b_id) = (a.simple(), b.simple());
        set_data(
            &db,
            boxset,
            &format!(
                r#"{{"LinkedChildren":[{{"Type":"Manual","ItemId":"{a_id}"}},{{"Type":"Manual","ItemId":"{b_id}"}},{{"Type":"LinkedAlternateVersion","ItemId":"{a_id}"}},{{"Type":"Manual","ItemId":"{b_id}"}}]}}"#
            ),
        )
        .await;

        let written = import_membership_once(&db, &VirtualPathExpander::identity())
            .await
            .expect("import");

        assert_eq!(written, 2);
        assert_eq!(
            links(&db).await,
            vec![
                (guid_to_db(boxset), guid_to_db(b), 0, 1),
                (guid_to_db(boxset), guid_to_db(a), 3, 2),
            ]
        );
    }

    /// A video's `LinkedAlternateVersions` entry resolves like a container's:
    /// a stale cached id falls through to the path.
    #[tokio::test]
    async fn a_linked_alternate_version_with_a_stale_id_resolves_by_path() {
        let db = test_db().await;
        db.record_adoption("10.11.8").await.expect("record");
        let (primary, alt) = (Uuid::new_v4(), Uuid::new_v4());
        for id in [primary, alt] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        set_path(&db, alt, "/m/alt.mkv").await;
        set_data(
            &db,
            primary,
            &format!(
                r#"{{"LinkedAlternateVersions":[{{"Type":"Manual","ItemId":"{}","Path":"/m/alt.mkv"}}]}}"#,
                Uuid::new_v4().simple()
            ),
        )
        .await;

        let written = import_membership_once(&db, &VirtualPathExpander::identity())
            .await
            .expect("import");

        assert_eq!(written, 1);
        assert_eq!(
            links(&db).await,
            vec![(guid_to_db(primary), guid_to_db(alt), 3, 0)]
        );
    }

    async fn link(db: &Database, parent: Uuid, child: Uuid, child_type: i64, order: i64) {
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, ?2, ?3, ?4)"#,
        )
        .bind(guid_to_db(parent))
        .bind(order)
        .bind(guid_to_db(child))
        .bind(child_type)
        .execute(db.writer())
        .await
        .expect("link");
    }

    async fn primary_and_key(db: &Database, id: Uuid) -> (Option<String>, Option<String>) {
        sql::query_as(
            r#"SELECT "PrimaryVersionId", "PresentationUniqueKey" FROM "BaseItems" WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .expect("row")
    }

    /// Sets `columns` (`"Col" = value` SQL, values bound in order) on `id`.
    async fn set_columns(db: &Database, id: Uuid, columns: &str, values: &[Option<String>]) {
        let sql = format!(r#"UPDATE "BaseItems" SET {columns} WHERE "Id" = ?1"#);
        let mut query = sql::query(sql::AssertSqlSafe(sql)).bind(guid_to_db(id));
        for value in values {
            query = query.bind(value.clone());
        }
        query.execute(db.writer()).await.expect("set columns");
    }

    async fn add_ancestor(db: &Database, item: Uuid, ancestor: Uuid) {
        sql::query(r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?1, ?2)"#)
            .bind(guid_to_db(item))
            .bind(guid_to_db(ancestor))
            .execute(db.writer())
            .await
            .expect("ancestor");
    }

    async fn ancestors(db: &Database, item: &str) -> Vec<String> {
        sql::query_scalar(
            r#"SELECT "ParentItemId" FROM "AncestorIds" WHERE "ItemId" = ?1 ORDER BY 1"#,
        )
        .bind(item)
        .fetch_all(db.pool())
        .await
        .expect("ancestors")
    }

    /// `(Type, OwnerId, PrimaryVersionId, PresentationUniqueKey, ParentId,
    /// TopParentId, IsInMixedFolder, DateLastRefreshed)` of `id`.
    type Shape = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
    );

    async fn shape(db: &Database, id: Uuid) -> Option<Shape> {
        sql::query_as(
            r#"SELECT "Type", "OwnerId", "PrimaryVersionId", "PresentationUniqueKey",
                      "ParentId", "TopParentId", "IsInMixedFolder", "DateLastRefreshed"
               FROM "BaseItems" WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .fetch_optional(db.pool())
        .await
        .expect("shape")
    }

    const DERIVATION: IdDerivation = IdDerivation::Jellyfin {
        program_data_path: None,
    };

    /// The persistence service [`rehome_local_versions`] copies through.
    fn store(db: &Database) -> FerrofinItemPersistenceService {
        FerrofinItemPersistenceService::new(db.clone())
    }

    /// A movies library's group and a home-video stack, both stored as a
    /// group's primary and its owned rows, under one library folder.
    struct Group {
        library: Uuid,
        primary: Uuid,
        stack: Uuid,
    }

    const PRIMARY: &str = "/m/Bridge (2014)/Bridge (2014) - 2160p.mkv";
    const ALTERNATE: &str = "/m/Bridge (2014)/Bridge (2014) - 1080p.mkv";
    const STACK: &str = "/h/Lesson/Lesson part 1.mp4";
    const PART: &str = "/h/Lesson/Lesson part 2.mp4";
    const MOVIE_PART: &str = "/h/Lesson/Lesson part 3.mp4";

    async fn seed_group(db: &Database) -> Group {
        let library = Uuid::from_u128(0x1001);
        seed_folder_item(db, library, BaseItemKind::CollectionFolder, "Movies", None).await;
        let primary = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, PRIMARY).unwrap();
        let stack = derive_item_id_with(&DERIVATION, BaseItemKind::Video, STACK).unwrap();
        for (id, kind, path) in [
            (primary, BaseItemKind::Movie, PRIMARY),
            (stack, BaseItemKind::Video, STACK),
        ] {
            seed_item(db, id, kind).await;
            set_path(db, id, path).await;
            set_columns(
                db,
                id,
                r#""ParentId" = ?2, "TopParentId" = ?2, "IsInMixedFolder" = ?3"#,
                &[
                    Some(guid_to_db(library)),
                    Some(i32::from(kind == BaseItemKind::Video).to_string()),
                ],
            )
            .await;
            add_ancestor(db, id, library).await;
        }
        set_data(
            db,
            primary,
            &format!(r#"{{"AdditionalParts":[],"LocalAlternateVersions":["{ALTERNATE}"]}}"#),
        )
        .await;
        set_data(
            db,
            stack,
            &format!(
                r#"{{"AdditionalParts":["{PART}","{MOVIE_PART}"],"LocalAlternateVersions":[]}}"#
            ),
        )
        .await;
        Group {
            library,
            primary,
            stack,
        }
    }

    /// The Tmdb id of [`seed_10_11_rows`]'s primary.
    const PRIMARY_TMDB: &str = "101332";

    /// The bench's 10.11 rows of [`seed_group`]'s groups: the local version
    /// (played, with the provider id 10.11 last copied from its primary,
    /// which the primary has since changed), the part, and an older scan's
    /// `Movie` part. Returns their ids.
    async fn seed_10_11_rows(db: &Database, g: &Group) -> [Uuid; 3] {
        let adopted = derive_item_id_with(&DERIVATION, BaseItemKind::Video, ALTERNATE).unwrap();
        let part = derive_item_id_with(&DERIVATION, BaseItemKind::Video, PART).unwrap();
        let older = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, MOVIE_PART).unwrap();
        for (id, kind, path, owner) in [
            (adopted, BaseItemKind::Video, ALTERNATE, Some(g.primary)),
            (part, BaseItemKind::Video, PART, Some(g.stack)),
            (older, BaseItemKind::Movie, MOVIE_PART, None),
        ] {
            seed_item(db, id, kind).await;
            set_path(db, id, path).await;
            set_columns(
                db,
                id,
                r#""OwnerId" = ?2, "PresentationUniqueKey" = ?3,
                   "DateLastRefreshed" = '2026-09-02 22:10:38.9466347'"#,
                &[owner.map(guid_to_db), Some(id.as_simple().to_string())],
            )
            .await;
        }
        link(db, g.primary, adopted, LOCAL_ALTERNATE_VERSION, 0).await;
        seed_provider_id(db, g.primary, "Tmdb", PRIMARY_TMDB).await;
        seed_provider_id(db, adopted, "Tmdb", "75780").await;
        let user = Uuid::from_u128(0x99);
        seed_user(db, user).await;
        seed_user_data(db, user, adopted, true, None).await;

        [adopted, part, older]
    }

    async fn refreshed(db: &Database, id: Uuid) -> Option<String> {
        shape(db, id).await.and_then(|shape| shape.7)
    }

    /// [`rederive_adopted_versions`] hands the local versions of a database
    /// adopted from 10.11 back to the scan, once its [`rehome_local_versions`]
    /// completed: their refresh stamps go, and only theirs (the primary keeps
    /// its own, and so does a home video's version, which 10.11 stored with
    /// its primary's type and upstream keeps). A 12.x or Ferrofin-native
    /// database is left as it is, and a second run, even after a scan stamped
    /// the version again, changes nothing.
    #[rstest::rstest]
    #[case::from_10_11_8(Some("10.11.8"), None, 1)]
    #[case::from_10_11_11(Some("10.11.11"), None, 1)]
    #[case::from_12_2(Some("12.2.0"), None, 0)]
    #[case::native(None, None, 0)]
    #[case::from_10_11_before_the_record(None, Some(false), 1)]
    #[case::from_12_before_the_record(None, Some(true), 0)]
    #[tokio::test]
    async fn adopted_10_11_versions_are_handed_back_to_the_scan_once(
        #[case] generation: Option<&str>,
        #[case] history_migrated_linked_children: Option<bool>,
        #[case] handed_back: u64,
    ) {
        const STAMP: &str = "2026-09-03 08:00:00.0000000";
        let db = test_db().await;
        if let Some(generation) = generation {
            db.record_adoption(generation).await.unwrap();
        }
        // A Ferrofin before 1.2 wrote no adoption record; Jellyfin's own
        // history, which adoption leaves untouched, tells the release.
        if let Some(migrated) = history_migrated_linked_children {
            sql::query(
                r#"CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT, "ProductVersion" TEXT)"#,
            )
            .execute(db.writer())
            .await
            .unwrap();
            let id = if migrated {
                "20260113120000_MigrateLinkedChildren"
            } else {
                "20250714044826_ResetJournalMode"
            };
            sql::query(r#"INSERT INTO "__EFMigrationsHistory" VALUES (?1, '9.0.0')"#)
                .bind(id)
                .execute(db.writer())
                .await
                .unwrap();
        }
        let g = seed_group(&db).await;
        seed_10_11_rows(&db, &g).await;
        set_columns(
            &db,
            g.primary,
            r#""DateLastRefreshed" = ?2"#,
            &[Some(STAMP.to_owned())],
        )
        .await;
        assert_eq!(
            rederive_adopted_versions(&db).await.unwrap(),
            0,
            "nothing is handed back before the rehome has completed"
        );
        rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();
        let alternate = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, ALTERNATE).unwrap();
        let adopted_stamp = refreshed(&db, alternate).await;
        assert!(adopted_stamp.is_some());
        let home_version = Uuid::from_u128(0x1002);
        seed_item(&db, home_version, BaseItemKind::Video).await;
        set_columns(
            &db,
            home_version,
            r#""OwnerId" = ?2, "PrimaryVersionId" = ?2, "DateLastRefreshed" = ?3"#,
            &[Some(guid_to_db(g.stack)), Some(STAMP.to_owned())],
        )
        .await;
        link(&db, g.stack, home_version, LOCAL_ALTERNATE_VERSION, 0).await;
        // A version merged by hand is its own title, not a local version.
        let merged = Uuid::from_u128(0x1003);
        seed_item(&db, merged, BaseItemKind::Movie).await;
        set_columns(
            &db,
            merged,
            r#""PrimaryVersionId" = ?2, "DateLastRefreshed" = ?3"#,
            &[Some(guid_to_db(g.primary)), Some(STAMP.to_owned())],
        )
        .await;
        link(&db, g.primary, merged, LINKED_ALTERNATE_VERSION, 1).await;

        assert_eq!(rederive_adopted_versions(&db).await.unwrap(), handed_back);
        assert_eq!(refreshed(&db, home_version).await.as_deref(), Some(STAMP));
        assert_eq!(refreshed(&db, merged).await.as_deref(), Some(STAMP));
        let expected = if handed_back > 0 {
            None
        } else {
            adopted_stamp.clone()
        };
        assert_eq!(refreshed(&db, alternate).await, expected);
        assert_eq!(refreshed(&db, g.primary).await.as_deref(), Some(STAMP));

        set_columns(
            &db,
            alternate,
            r#""DateLastRefreshed" = ?2"#,
            &[Some(STAMP.to_owned())],
        )
        .await;
        assert_eq!(rederive_adopted_versions(&db).await.unwrap(), 0);
        assert_eq!(refreshed(&db, alternate).await.as_deref(), Some(STAMP));
    }

    /// A 10.11 `Data` carries both path lists on every video, almost always
    /// empty: only the videos whose list holds an entry are read, so the
    /// boot repair does not hold every video's `Data` to find its few
    /// versions. A `Data` that is not JSON is skipped, as before, without
    /// failing the query.
    #[tokio::test]
    async fn only_videos_whose_list_holds_an_entry_are_listed() {
        let db = test_db().await;
        let [versions, empty, parts, broken] = [0x11, 0x12, 0x13, 0x14].map(Uuid::from_u128);
        for (id, data) in [
            (
                versions,
                r#"{"AdditionalParts":[],"LocalAlternateVersions":["/m/A/A - 4K.mkv"]}"#,
            ),
            (
                empty,
                r#"{"AdditionalParts":[],"LocalAlternateVersions":[]}"#,
            ),
            (
                parts,
                r#"{"AdditionalParts":["/m/B/B - part2.mkv"],"LocalAlternateVersions":[]}"#,
            ),
            (broken, r#"{"LocalAlternateVersions":["/m/C/C - 4K.mkv"]"#),
        ] {
            seed_item(&db, id, BaseItemKind::Movie).await;
            set_path(&db, id, &format!("/m/{id}.mkv")).await;
            set_data(&db, id, data).await;
        }
        let [parts_key, versions_key] = crate::item_data::RESOLVED_VIDEO_PATH_LISTS;
        let listed = |rows: Vec<GroupRow>| rows.into_iter().map(|row| row.id).collect::<Vec<_>>();
        assert_eq!(
            listed(listing_videos(&db, versions_key).await.unwrap()),
            vec![guid_to_db(versions)]
        );
        assert_eq!(
            listed(listing_videos(&db, parts_key).await.unwrap()),
            vec![guid_to_db(parts)]
        );
    }

    /// The bench's adopted Jellyfin 10.11 shape: a movie's local version is
    /// a `Video` it owns — no parent, no top parent, no pointer, keyed by its
    /// own id — linked under it as `MigrateLinkedChildren` imports it; a
    /// stack's part is a `Video` it owns with no parent and its own folder
    /// state, and an older scan's part a `Movie` of its own. The repair
    /// moves the version to its `Movie` id with its user data and refresh
    /// stamp — its stale provider id replaced by its primary's, as the
    /// primary's save copies — the older part to its `Video` id as the
    /// scan's re-key does (refresh stamp cleared), gives all their owner's
    /// place, and leaves the result alone on a second run, even with its
    /// once-key cleared.
    #[tokio::test]
    async fn local_versions_and_parts_take_their_owners_shape() {
        let db = test_db().await;
        let g = seed_group(&db).await;
        let [adopted, part, older] = seed_10_11_rows(&db, &g).await;
        let rehomed = rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();
        assert_eq!(
            rehomed,
            RehomedVersions {
                rekeyed: 2,
                versions: 1,
                parts: 2
            }
        );
        let (primary, library) = (guid_to_db(g.primary), Some(guid_to_db(g.library)));
        let alternate = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, ALTERNATE).unwrap();
        assert!(!exists(&db, adopted).await);
        assert_eq!(
            shape(&db, alternate).await,
            Some((
                stored_type_name(BaseItemKind::Movie).unwrap().to_owned(),
                Some(primary.clone()),
                Some(primary.clone()),
                Some(g.primary.as_simple().to_string()),
                library.clone(),
                library.clone(),
                false,
                Some("2026-09-02 22:10:38.9466347".to_owned()),
            ))
        );
        assert_eq!(
            ancestors(&db, &guid_to_db(alternate)).await,
            vec![guid_to_db(g.library)]
        );
        let played: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1 AND "Played" = 1
                 AND "CustomDataKey" = ?2"#,
        )
        .bind(guid_to_db(alternate))
        .bind(alternate.to_string())
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(played, 1, "its user data moves with it");
        assert_eq!(
            provider_ids(&db, alternate).await,
            vec![("Tmdb".to_owned(), PRIMARY_TMDB.to_owned())],
            "its provider ids are its primary's, copied by the primary's save"
        );
        assert_eq!(pending_copies(&db).await.unwrap(), BTreeSet::new());
        assert_eq!(
            links(&db).await,
            vec![(primary.clone(), guid_to_db(alternate), 2, 0)]
        );
        let video = stored_type_name(BaseItemKind::Video).unwrap().to_owned();
        let stack = Some(guid_to_db(g.stack));
        let moved_part = derive_item_id_with(&DERIVATION, BaseItemKind::Video, MOVIE_PART).unwrap();
        assert!(!exists(&db, older).await);
        // The 10.11 part stays what it was; the older scan's `Movie` changes
        // kind, refreshed as a part on the next scan (as the scan's re-key).
        for (id, stays) in [(part, true), (moved_part, false)] {
            let (type_, owner, pointer, _, parent, top, mixed, refreshed) =
                shape(&db, id).await.expect("part");
            assert_eq!(
                (type_, owner, pointer, parent, top, mixed),
                (
                    video.clone(),
                    stack.clone(),
                    None,
                    library.clone(),
                    library.clone(),
                    true
                )
            );
            assert_eq!(refreshed.is_some(), stays, "refresh stamp of {id}");
            assert_eq!(
                ancestors(&db, &guid_to_db(id)).await,
                vec![guid_to_db(g.library)]
            );
        }

        assert_eq!(
            rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
                .await
                .unwrap(),
            RehomedVersions::default()
        );
        sql::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'rehome_local_versions_v12'"#)
            .execute(db.writer())
            .await
            .unwrap();
        assert_eq!(
            rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
                .await
                .unwrap(),
            RehomedVersions::default(),
            "the repaired shape is the 12.x one"
        );
    }

    /// `OfficialRating`, `InheritedParentalRatingValue`/`SubValue`, `Name`,
    /// `Overview`, `CommunityRating`, `Genres` and `ProductionYear` of `id`.
    type Copied = (
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<f64>,
        Option<String>,
        Option<i64>,
    );

    async fn copied(db: &Database, id: Uuid) -> Copied {
        sql::query_as(
            r#"SELECT "OfficialRating", "InheritedParentalRatingValue",
                      "InheritedParentalRatingSubValue", "Name", "Overview",
                      "CommunityRating", "Genres", "ProductionYear"
               FROM "BaseItems" WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .expect("copied columns")
    }

    async fn provider_ids(db: &Database, id: Uuid) -> Vec<(String, String)> {
        sql::query_as(
            r#"SELECT "ProviderId", "ProviderValue" FROM "BaseItemProviders"
               WHERE "ItemId" = ?1 ORDER BY 1"#,
        )
        .bind(guid_to_db(id))
        .fetch_all(db.pool())
        .await
        .expect("provider ids")
    }

    /// The synthetic fixture's Jellyfin 10.11.8 group: two version files,
    /// the alternate a `Video` under its own id with its own name and an
    /// older rating than the primary's (`G`, where the primary was since
    /// rated `MA15+`), pointing at nothing. Jellyfin 12.x deletes that row
    /// and its scan re-creates it under the `Movie` id and saves the primary,
    /// whose save copies its metadata to it (`Video.cs:560-575,704-726`):
    /// so the repair that moves it instead gives it the primary's rating
    /// (scored), overview, community rating, genres, year and provider ids.
    /// Its name is its own, as the version's.
    #[tokio::test]
    async fn a_moved_version_takes_what_its_primarys_save_copies() {
        let db = test_db().await;
        let g = seed_group(&db).await;
        let [adopted, ..] = seed_10_11_rows(&db, &g).await;
        set_columns(
            &db,
            g.primary,
            r#""OfficialRating" = ?2, "Overview" = ?3, "CommunityRating" = 7.5,
               "Genres" = 'Adventure', "ProductionYear" = 2014"#,
            &[
                Some("MA15+".to_owned()),
                Some("An invented adoption fixture.".to_owned()),
            ],
        )
        .await;
        set_columns(
            &db,
            adopted,
            r#""Name" = ?2, "OfficialRating" = 'G'"#,
            &[Some("Bridge (2014) - 1080p".to_owned())],
        )
        .await;
        seed_provider_id(&db, g.primary, "Tmdb", "990000005").await;
        let store = store(&db);
        store.set_rating_scorer(std::sync::Arc::new(
            crate::item_visibility::ItemVisibility::new(
                db.clone(),
                crate::test_support::item_repository_over(db.clone()),
                std::sync::Arc::new(crate::localization_manager::LocalizationManager::new("US")),
                "/server/data".to_owned(),
            ),
        ));

        let rehomed = rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store)
            .await
            .unwrap();

        assert_eq!((rehomed.rekeyed, rehomed.versions), (2, 1));
        let alternate = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, ALTERNATE).unwrap();
        assert_eq!(
            copied(&db, alternate).await,
            (
                Some("MA15+".to_owned()),
                Some(15),
                Some(3),
                Some("Bridge (2014) - 1080p".to_owned()),
                Some("An invented adoption fixture.".to_owned()),
                Some(7.5),
                Some("Adventure".to_owned()),
                Some(2014),
            )
        );
        assert_eq!(
            provider_ids(&db, alternate).await,
            vec![("Tmdb".to_owned(), "990000005".to_owned())]
        );
    }

    /// A version stored under its `Movie` id but not linked under its
    /// primary: upstream's scan finds the primary's version links short and
    /// saves it, copying to its versions — so the repair that links it
    /// copies. One already linked (the 12.x shape) is left as it is, its own
    /// rating kept: upstream saves no primary for it.
    #[rstest::rstest]
    #[case::unlinked(false, "PG-13")]
    #[case::linked(true, "G")]
    #[tokio::test]
    async fn a_version_linked_by_the_repair_takes_its_primarys_rating(
        #[case] already_linked: bool,
        #[case] expected: &str,
    ) {
        let db = test_db().await;
        let g = seed_group(&db).await;
        let alternate = seed_placed_version(&db, &g).await;
        if already_linked {
            link(&db, g.primary, alternate, LOCAL_ALTERNATE_VERSION, 0).await;
        }

        let rehomed = rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();

        assert_eq!(rehomed.versions, usize::from(!already_linked));
        assert_eq!(copied(&db, alternate).await.0.as_deref(), Some(expected));
    }

    /// [`seed_group`]'s local version stored under its `Movie` id in its
    /// primary's place but not linked under it, rated `G` where the primary
    /// is rated `PG-13`. Returns its id.
    async fn seed_placed_version(db: &Database, g: &Group) -> Uuid {
        let alternate = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, ALTERNATE).unwrap();
        seed_item(db, alternate, BaseItemKind::Movie).await;
        set_path(db, alternate, ALTERNATE).await;
        set_columns(
            db,
            alternate,
            r#""OwnerId" = ?2, "PrimaryVersionId" = ?2, "PresentationUniqueKey" = ?3,
               "ParentId" = ?4, "TopParentId" = ?4, "IsInMixedFolder" = 0,
               "OfficialRating" = 'G'"#,
            &[
                Some(guid_to_db(g.primary)),
                Some(g.primary.as_simple().to_string()),
                Some(guid_to_db(g.library)),
            ],
        )
        .await;
        add_ancestor(db, alternate, g.library).await;
        set_columns(db, g.primary, r#""OfficialRating" = 'PG-13'"#, &[]).await;
        alternate
    }

    /// A persistence service whose copy fails, as a storage failure would;
    /// nothing else of it is used.
    struct FailingCopy;

    fn unused<T>() -> Result<T, ServiceError> {
        Err(ServiceError::Backend("not used by the repair".to_owned()))
    }

    #[async_trait::async_trait]
    impl ItemPersistenceService for FailingCopy {
        async fn delete_items(&self, _: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
            unused()
        }
        async fn deletion_closure(
            &self,
            _: &[Uuid],
        ) -> Result<Vec<ferrofin_db::entities::base_items::BaseItemEntity>, ServiceError> {
            unused()
        }
        async fn save_items(
            &self,
            _: &[ferrofin_db::entities::base_items::BaseItemEntity],
        ) -> Result<(), ServiceError> {
            unused()
        }
        async fn set_primary_version_id(
            &self,
            _: Uuid,
            _: Option<Uuid>,
        ) -> Result<(), ServiceError> {
            unused()
        }
        async fn copy_metadata_to_owned_videos(
            &self,
            _: &[Uuid],
            _: bool,
            _: bool,
        ) -> Result<usize, ServiceError> {
            Err(ServiceError::Backend("disk I/O error".to_owned()))
        }
        async fn save_item_images_if_unchanged(
            &self,
            _: Uuid,
            _: &[ferrofin_traits::options::ItemImageInfo],
            _: &[ferrofin_traits::options::ItemImageInfo],
        ) -> Result<bool, ServiceError> {
            unused()
        }
        async fn set_parent_id(&self, _: Uuid, _: Uuid) -> Result<(), ServiceError> {
            unused()
        }
        async fn set_collection_type(&self, _: Uuid, _: &str) -> Result<(), ServiceError> {
            unused()
        }
        async fn save_item_values(&self, _: Uuid, _: &[(i32, String)]) -> Result<(), ServiceError> {
            unused()
        }
        async fn item_exists(&self, _: Uuid) -> Result<bool, ServiceError> {
            unused()
        }
        async fn set_ancestors(&self, _: Uuid, _: &[Uuid]) -> Result<(), ServiceError> {
            unused()
        }
        async fn reattach_user_data(
            &self,
            _: &ferrofin_db::entities::base_items::BaseItemEntity,
        ) -> Result<(), ServiceError> {
            unused()
        }
        async fn update_inherited_values(&self) -> Result<(), ServiceError> {
            unused()
        }
    }

    /// The moves and links commit before the copy: when the copy fails the
    /// boot stops with the version moved but not yet given its primary's
    /// rating, the primary still owed its copy and the repair not marked
    /// done. The next boot, finding the version in place, makes the copy,
    /// then clears what was owed and marks the repair done.
    #[tokio::test]
    async fn a_failed_copy_is_made_on_the_next_boot() {
        let db = test_db().await;
        let g = seed_group(&db).await;
        let [adopted, ..] = seed_10_11_rows(&db, &g).await;
        set_columns(&db, g.primary, r#""OfficialRating" = 'PG-13'"#, &[]).await;
        set_columns(&db, adopted, r#""OfficialRating" = 'G'"#, &[]).await;
        let alternate = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, ALTERNATE).unwrap();

        assert!(
            rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &FailingCopy)
                .await
                .is_err()
        );
        assert_eq!(copied(&db, alternate).await.0.as_deref(), Some("G"));
        assert_eq!(
            pending_copies(&db).await.unwrap(),
            BTreeSet::from([g.primary])
        );
        assert!(
            db.meta_get("rehome_local_versions_v12")
                .await
                .unwrap()
                .is_none()
        );

        rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();
        assert_eq!(copied(&db, alternate).await.0.as_deref(), Some("PG-13"));
        assert_eq!(pending_copies(&db).await.unwrap(), BTreeSet::new());
        assert!(db.meta_get(COPY_KEY).await.unwrap().is_none());
        assert!(
            db.meta_get("rehome_local_versions_v12")
                .await
                .unwrap()
                .is_some()
        );
    }

    /// A boot that stopped after a version's link committed but before its
    /// primary's copy leaves nothing to move or link — only the copy owed.
    /// The next boot makes it before marking the repair done.
    #[tokio::test]
    async fn a_copy_owed_by_a_stopped_boot_is_made_with_nothing_left_to_move() {
        let db = test_db().await;
        let g = seed_group(&db).await;
        let alternate = seed_placed_version(&db, &g).await;
        link(&db, g.primary, alternate, LOCAL_ALTERNATE_VERSION, 0).await;
        db.meta_set(COPY_KEY, &g.primary.to_string()).await.unwrap();

        let rehomed = rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();

        assert_eq!(rehomed, RehomedVersions::default());
        assert_eq!(copied(&db, alternate).await.0.as_deref(), Some("PG-13"));
        assert!(db.meta_get(COPY_KEY).await.unwrap().is_none());
        assert!(
            db.meta_get("rehome_local_versions_v12")
                .await
                .unwrap()
                .is_some()
        );
    }

    /// An episode's group takes the shape the TV walk plans
    /// (`ResolveVideos<Episode>`): a version stored as an episode of its own
    /// is owned by, points at and is linked under the primary, in its season;
    /// a part stored as an episode moves to its `Video` id, owned by it.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one group's seed, then its three rows checked
    async fn episode_versions_and_parts_take_their_owners_shape() {
        const EPISODE: &str = "/tv/Show/Season 1/Show - S01E01 - 1080p.mkv";
        const VERSION: &str = "/tv/Show/Season 1/Show - S01E01 - 720p.mkv";
        const PART: &str = "/tv/Show/Season 1/Show - S01E01 - 1080p - part2.mkv";
        let db = test_db().await;
        let library = Uuid::from_u128(0x2001);
        let season = Uuid::from_u128(0x2002);
        seed_folder_item(&db, library, BaseItemKind::CollectionFolder, "Shows", None).await;
        seed_folder_item(&db, season, BaseItemKind::Season, "Season 1", None).await;
        let id = |kind, path| derive_item_id_with(&DERIVATION, kind, path).unwrap();
        let (primary, version) = (
            id(BaseItemKind::Episode, EPISODE),
            id(BaseItemKind::Episode, VERSION),
        );
        let stored_part = id(BaseItemKind::Episode, PART);
        for (item, path, mixed) in [
            (primary, EPISODE, "1"),
            (version, VERSION, "0"),
            (stored_part, PART, "0"),
        ] {
            seed_item(&db, item, BaseItemKind::Episode).await;
            set_path(&db, item, path).await;
            set_columns(
                &db,
                item,
                r#""ParentId" = ?2, "TopParentId" = ?3, "IsInMixedFolder" = ?4,
                   "PresentationUniqueKey" = ?5"#,
                &[
                    Some(guid_to_db(season)),
                    Some(guid_to_db(library)),
                    Some(mixed.to_owned()),
                    Some(item.as_simple().to_string()),
                ],
            )
            .await;
            add_ancestor(&db, item, library).await;
            add_ancestor(&db, item, season).await;
        }
        set_data(
            &db,
            primary,
            &format!(r#"{{"AdditionalParts":["{PART}"],"LocalAlternateVersions":["{VERSION}"]}}"#),
        )
        .await;

        let rehomed = rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();

        assert_eq!(
            rehomed,
            RehomedVersions {
                rekeyed: 1,
                versions: 1,
                parts: 1
            }
        );
        let (owner, parent, top) = (
            Some(guid_to_db(primary)),
            Some(guid_to_db(season)),
            Some(guid_to_db(library)),
        );
        let (type_, version_owner, pointer, key, version_parent, version_top, mixed, _) =
            shape(&db, version).await.expect("version");
        assert_eq!(
            (
                type_,
                version_owner,
                pointer,
                key,
                version_parent,
                version_top,
                mixed
            ),
            (
                stored_type_name(BaseItemKind::Episode).unwrap().to_owned(),
                owner.clone(),
                owner.clone(),
                Some(primary.as_simple().to_string()),
                parent.clone(),
                top.clone(),
                true
            )
        );
        assert!(
            links(&db)
                .await
                .contains(&(guid_to_db(primary), guid_to_db(version), 2, 0))
        );
        assert!(!exists(&db, stored_part).await);
        let part = id(BaseItemKind::Video, PART);
        let (type_, part_owner, pointer, _, part_parent, part_top, mixed, _) =
            shape(&db, part).await.expect("part");
        assert_eq!(
            (type_, part_owner, pointer, part_parent, part_top, mixed),
            (
                stored_type_name(BaseItemKind::Video).unwrap().to_owned(),
                owner,
                None,
                parent,
                top,
                true
            )
        );
        assert_eq!(
            ancestors(&db, &guid_to_db(part)).await,
            ancestors(&db, &guid_to_db(primary)).await
        );
    }

    /// The art folder named after `id` under `art`, N-format.
    fn art_folder(art: &Path, id: Uuid) -> std::path::PathBuf {
        let n = id.as_simple().to_string();
        art.join(&n[..2]).join(&n)
    }

    /// Makes every re-key transaction fail at its commit: a moved row gets
    /// an ancestor that does not exist (a deferred foreign-key violation).
    async fn fail_moves(db: &Database) {
        sql::query(
            r#"CREATE TRIGGER "TestFailMove" AFTER UPDATE OF "Id" ON "BaseItems"
               BEGIN INSERT INTO "AncestorIds" ("ItemId", "ParentItemId")
                     VALUES (NEW."Id", '00000000-0000-0000-0000-00000000DEAD'); END"#,
        )
        .execute(db.writer())
        .await
        .unwrap();
    }

    /// A move whose transaction fails is undone with its folders — the
    /// moving row's art folder back at its old name, the stored target's own
    /// folder back from `.rekey-aside` — its row is left as it was, and the
    /// repair is not marked done. The next boot moves it: the adopted row
    /// users played wins over the bare stored target (the scan's fold rule),
    /// takes its id and its folder name, and the set-aside folder goes.
    #[tokio::test]
    async fn a_failed_move_is_undone_and_tried_again() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let art = tmp.path().join("library");
        let g = seed_group(&db).await;
        let [adopted, ..] = seed_10_11_rows(&db, &g).await;
        let target = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, ALTERNATE).unwrap();
        seed_named_item(&db, target, BaseItemKind::Movie, "bare").await;
        set_path(&db, target, ALTERNATE).await;
        for (id, file) in [(adopted, "poster.jpg"), (target, "own.jpg")] {
            std::fs::create_dir_all(art_folder(&art, id)).unwrap();
            std::fs::write(art_folder(&art, id).join(file), b"x").unwrap();
        }
        fail_moves(&db).await;

        let rehomed =
            rehome_local_versions(&db, &DERIVATION, &NO_PATHS, Some(&art), None, &store(&db))
                .await
                .unwrap();
        assert_eq!(rehomed.rekeyed, 0);
        assert!(exists(&db, adopted).await && exists(&db, target).await);
        assert!(art_folder(&art, adopted).join("poster.jpg").is_file());
        assert!(art_folder(&art, target).join("own.jpg").is_file());
        let aside = format!("{}.rekey-aside", art_folder(&art, target).display());
        assert!(!Path::new(&aside).exists(), "nothing left aside");
        assert_eq!(
            db.meta_get("rehome_local_versions_v12").await.unwrap(),
            None
        );

        sql::query(r#"DROP TRIGGER "TestFailMove""#)
            .execute(db.writer())
            .await
            .unwrap();
        let rehomed =
            rehome_local_versions(&db, &DERIVATION, &NO_PATHS, Some(&art), None, &store(&db))
                .await
                .unwrap();
        // The version and the older scan's `Movie` part.
        assert_eq!((rehomed.rekeyed, rehomed.versions), (2, 1));
        assert!(!exists(&db, adopted).await);
        let name: Option<String> =
            sql::query_scalar(r#"SELECT "Name" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(target))
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_ne!(name.as_deref(), Some("bare"), "the played row won");
        assert!(art_folder(&art, target).join("poster.jpg").is_file());
        assert!(!art_folder(&art, adopted).exists());
        assert!(!Path::new(&aside).exists(), "the target's own folder went");
        assert!(
            db.meta_get("rehome_local_versions_v12")
                .await
                .unwrap()
                .is_some()
        );
    }

    /// A stored target users made more of than of the adopted row keeps its
    /// row: the adopted one folds into it, and it becomes the version.
    #[tokio::test]
    async fn a_stored_target_users_made_more_of_keeps_its_row() {
        let db = test_db().await;
        let g = seed_group(&db).await;
        let adopted = derive_item_id_with(&DERIVATION, BaseItemKind::Video, ALTERNATE).unwrap();
        let target = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, ALTERNATE).unwrap();
        seed_item(&db, adopted, BaseItemKind::Video).await;
        seed_named_item(&db, target, BaseItemKind::Movie, "kept").await;
        for id in [adopted, target] {
            set_path(&db, id, ALTERNATE).await;
        }
        let user = Uuid::from_u128(0x98);
        seed_user(&db, user).await;
        seed_user_data(&db, user, target, true, None).await;

        let rehomed = rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();
        assert_eq!((rehomed.rekeyed, rehomed.versions), (1, 1));
        assert!(!exists(&db, adopted).await);
        let name: Option<String> =
            sql::query_scalar(r#"SELECT "Name" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(target))
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(name.as_deref(), Some("kept"));
        assert_eq!(owner_of(&db, target).await, Some(guid_to_db(g.primary)));
    }

    /// The group edges: a path two primaries list goes to the first (by id);
    /// a child that is itself a primary stays one while its own version
    /// joins it; two rows at one path are one file, as the scan's re-key has
    /// it: the one users made more of (here: a collection links it) moves to
    /// the primary's kind's id and the other folds into it; a linked (3)
    /// link of a local version becomes local (2).
    #[tokio::test]
    async fn group_edges_resolve_like_the_scan() {
        let db = test_db().await;
        let movie = |db: &Database, id: Uuid, kind: BaseItemKind, path: &'static str| {
            let db = db.clone();
            async move {
                seed_item(&db, id, kind).await;
                set_path(&db, id, path).await;
            }
        };
        // Two primaries listing one path.
        let [first, second, shared] = [0x71, 0x72, 0x73].map(Uuid::from_u128);
        movie(&db, first, BaseItemKind::Movie, "/e/A/A.mkv").await;
        movie(&db, second, BaseItemKind::Movie, "/e/A/A - 4k.mkv").await;
        movie(&db, shared, BaseItemKind::Movie, "/e/A/A - 720p.mkv").await;
        for id in [first, second] {
            set_data(
                &db,
                id,
                r#"{"LocalAlternateVersions":["/e/A/A - 720p.mkv"]}"#,
            )
            .await;
        }
        // A chain: top lists middle, middle lists leaf.
        let [top, middle, leaf] = [0x81, 0x82, 0x83].map(Uuid::from_u128);
        movie(&db, top, BaseItemKind::Movie, "/e/B/B.mkv").await;
        movie(&db, middle, BaseItemKind::Movie, "/e/B/B - 1080p.mkv").await;
        movie(&db, leaf, BaseItemKind::Movie, "/e/B/B - 720p.mkv").await;
        set_data(
            &db,
            top,
            r#"{"LocalAlternateVersions":["/e/B/B - 1080p.mkv"]}"#,
        )
        .await;
        set_data(
            &db,
            middle,
            r#"{"LocalAlternateVersions":["/e/B/B - 720p.mkv"]}"#,
        )
        .await;
        // Two rows at one path, and a linked link.
        let [primary, as_movie, as_video] = [0x91, 0x92, 0x93].map(Uuid::from_u128);
        movie(&db, primary, BaseItemKind::Movie, "/e/C/C.mkv").await;
        movie(&db, as_movie, BaseItemKind::Movie, "/e/C/C - 720p.mkv").await;
        movie(&db, as_video, BaseItemKind::Video, "/e/C/C - 720p.mkv").await;
        set_data(
            &db,
            primary,
            r#"{"LocalAlternateVersions":["/e/C/C - 720p.mkv"]}"#,
        )
        .await;
        link(&db, primary, as_movie, LINKED_ALTERNATE_VERSION, 0).await;

        let rehomed = rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();
        assert_eq!(
            rehomed,
            RehomedVersions {
                rekeyed: 1,
                versions: 3,
                parts: 0
            }
        );
        assert_eq!(owner_of(&db, shared).await, Some(guid_to_db(first)));
        assert_eq!(owner_of(&db, middle).await, None, "a primary stays one");
        assert_eq!(owner_of(&db, leaf).await, Some(guid_to_db(middle)));
        // A lone row of the kind keeps its id; the two at one path are one.
        let version =
            derive_item_id_with(&DERIVATION, BaseItemKind::Movie, "/e/C/C - 720p.mkv").unwrap();
        assert!(!exists(&db, as_movie).await && !exists(&db, as_video).await);
        assert_eq!(owner_of(&db, version).await, Some(guid_to_db(primary)));
        let all = links(&db).await;
        assert_eq!(
            all.iter()
                .filter(|(_, child, ..)| *child == guid_to_db(shared))
                .count(),
            1
        );
        assert!(all.contains(&(guid_to_db(primary), guid_to_db(version), 2, 0)));
    }

    /// Before it changes anything on a file-backed database the repair
    /// copies the file to `<db>.pre-rehome`; with nothing to change it
    /// takes none.
    #[tokio::test]
    async fn a_snapshot_is_taken_only_when_there_is_work() {
        let tmp = tempfile::tempdir().unwrap();
        let open = |name: &str| {
            let url = format!("sqlite://{}", tmp.path().join(name).display());
            async move {
                let db = Database::connect(&url).await.unwrap();
                db.run_migrations().await.unwrap();
                db
            }
        };
        let quiet = open("quiet.db").await;
        rehome_local_versions(&quiet, &DERIVATION, &NO_PATHS, None, None, &store(&quiet))
            .await
            .unwrap();
        assert!(!tmp.path().join("quiet.db.pre-rehome").exists());

        let db = open("jellyfin.db").await;
        let g = seed_group(&db).await;
        seed_10_11_rows(&db, &g).await;
        rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
            .await
            .unwrap();
        assert!(tmp.path().join("jellyfin.db.pre-rehome").is_file());
    }

    /// A Jellyfin 12.x database's groups already have the shape: nothing is
    /// written. A version link whose child sits in another folder (a merge
    /// stored as an owned version) is no group of the folder's and is left
    /// as it is.
    #[tokio::test]
    async fn the_12_x_shape_is_left_alone() {
        let db = test_db().await;
        let g = seed_group(&db).await;
        let alternate = derive_item_id_with(&DERIVATION, BaseItemKind::Movie, ALTERNATE).unwrap();
        let part = derive_item_id_with(&DERIVATION, BaseItemKind::Video, PART).unwrap();
        let elsewhere = Uuid::from_u128(0x77);
        let (primary, library) = (guid_to_db(g.primary), guid_to_db(g.library));
        for (id, kind, path, owner, mixed) in [
            (alternate, BaseItemKind::Movie, ALTERNATE, g.primary, "0"),
            // Created outside its stack's folder state: a 12.x part keeps it.
            (part, BaseItemKind::Video, PART, g.stack, "0"),
            (
                elsewhere,
                BaseItemKind::Video,
                "/m/Other/Other.mkv",
                g.primary,
                "0",
            ),
        ] {
            seed_item(&db, id, kind).await;
            set_path(&db, id, path).await;
            let version = (kind == BaseItemKind::Movie).then(|| primary.clone());
            set_columns(
                &db,
                id,
                r#""OwnerId" = ?2, "ParentId" = ?3, "TopParentId" = ?3, "IsInMixedFolder" = ?4,
                   "PrimaryVersionId" = ?5, "PresentationUniqueKey" = ?6"#,
                &[
                    Some(guid_to_db(owner)),
                    Some(library.clone()),
                    Some(mixed.to_owned()),
                    version,
                    Some(g.primary.as_simple().to_string()),
                ],
            )
            .await;
            add_ancestor(&db, id, g.library).await;
        }
        link(&db, g.primary, alternate, LOCAL_ALTERNATE_VERSION, 0).await;
        link(&db, g.primary, elsewhere, LOCAL_ALTERNATE_VERSION, 1).await;
        let before = (
            shape(&db, alternate).await,
            shape(&db, part).await,
            shape(&db, elsewhere).await,
            links(&db).await,
        );

        assert_eq!(
            rehome_local_versions(&db, &DERIVATION, &NO_PATHS, None, None, &store(&db))
                .await
                .unwrap(),
            RehomedVersions::default()
        );
        let after = (
            shape(&db, alternate).await,
            shape(&db, part).await,
            shape(&db, elsewhere).await,
            links(&db).await,
        );
        assert_eq!(before, after);
    }

    /// `FixIncorrectOwnerIdRelationships` step 2 keeps a video's own local
    /// version and stacked part owned — by a `ChildType` 2 link or by a path
    /// its `Data` lists — and still unowns a movie another movie owns for no
    /// such reason.
    #[tokio::test]
    async fn owned_versions_and_parts_keep_their_owner() {
        let db = test_db().await;
        let [primary, linked, listed, part, stray] =
            [0x61, 0x62, 0x63, 0x64, 0x65].map(Uuid::from_u128);
        seed_item(&db, primary, BaseItemKind::Movie).await;
        for id in [linked, listed, part] {
            seed_item(&db, id, BaseItemKind::Video).await;
        }
        seed_item(&db, stray, BaseItemKind::Movie).await;
        set_path(&db, listed, "/m/M/M - 720p.mkv").await;
        set_path(&db, part, "/m/M/M cd2.mkv").await;
        set_data(
            &db,
            primary,
            r#"{"LocalAlternateVersions":["/m/M/M - 720p.mkv"],"AdditionalParts":["/m/M/M cd2.mkv"]}"#,
        )
        .await;
        link(&db, primary, linked, LOCAL_ALTERNATE_VERSION, 0).await;
        for id in [linked, listed, part, stray] {
            set_columns(&db, id, r#""OwnerId" = ?2"#, &[Some(guid_to_db(primary))]).await;
        }

        fix_owner_id_relationships(&db).await.unwrap();
        for id in [linked, listed, part] {
            assert_eq!(owner_of(&db, id).await, Some(guid_to_db(primary)));
        }
        assert_eq!(owner_of(&db, stray).await, None);
    }

    /// Ferrofin's same-folder merges were written as local (2) links: the
    /// repair re-types them linked (3), as upstream writes every merge, and
    /// leaves a scanner-owned local version and a 10.11 adoption's listed
    /// one alone. A second run is a no-op.
    #[tokio::test]
    async fn merged_version_links_are_retyped_once() {
        let db = test_db().await;
        let [primary, merged, owned, listed, extra] =
            [0x51, 0x52, 0x53, 0x54, 0x55].map(Uuid::from_u128);
        for id in [primary, merged, owned, listed, extra] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        set_path(&db, listed, "/m/Movie/Movie - 720p.mkv").await;
        set_data(
            &db,
            primary,
            r#"{"LocalAlternateVersions":["/m/Movie/Movie - 720p.mkv"]}"#,
        )
        .await;
        for (id, extra_type) in [(owned, None), (extra, Some(1))] {
            sql::query(
                r#"UPDATE "BaseItems" SET "OwnerId" = ?2, "ExtraType" = ?3 WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(guid_to_db(primary))
            .bind(extra_type)
            .execute(db.writer())
            .await
            .expect("owner");
        }
        for (order, child) in [merged, owned, listed, extra].into_iter().enumerate() {
            let order = i64::try_from(order).expect("order");
            link(&db, primary, child, LOCAL_ALTERNATE_VERSION, order).await;
        }

        assert_eq!(retype_merged_version_links(&db).await.expect("retype"), 2);
        let types: Vec<(String, i64)> = links(&db)
            .await
            .into_iter()
            .map(|(_, child, child_type, _)| (child, child_type))
            .collect();
        assert_eq!(
            types,
            vec![
                (guid_to_db(merged), LINKED_ALTERNATE_VERSION),
                (guid_to_db(owned), LOCAL_ALTERNATE_VERSION),
                (guid_to_db(listed), LOCAL_ALTERNATE_VERSION),
                (guid_to_db(extra), LINKED_ALTERNATE_VERSION),
            ]
        );

        // A merge row written after the repair is not its to touch again.
        link(&db, merged, owned, LOCAL_ALTERNATE_VERSION, 0).await;
        assert_eq!(retype_merged_version_links(&db).await.expect("again"), 0);
        assert_eq!(links(&db).await.len(), 5);
    }

    /// 12.1 `RepairAlternateVersionLinks`: children take their primary from
    /// `LinkedChildren` (chains resolve to the root, Local beats Linked), a
    /// self-link is ignored, a loop keeps its lowest id, a primary that is
    /// itself marked as a version is promoted unless it is owned — and the
    /// pass runs once.
    #[tokio::test]
    #[allow(clippy::many_single_char_names)] // the upstream test's own letters
    async fn alternate_version_links_repair_matches_12_1() {
        let db = test_db().await;
        let ids: Vec<Uuid> = (0x31..=0x3A).map(Uuid::from_u128).collect();
        let [p, a, b, c, d, e, q, r, owner, s] = ids[..] else {
            unreachable!()
        };
        for id in &ids {
            seed_item(&db, *id, BaseItemKind::Movie).await;
        }
        // p ← a (Local) ← b (Linked): b resolves to p through a.
        link(&db, p, a, LOCAL_ALTERNATE_VERSION, 0).await;
        link(&db, a, b, LINKED_ALTERNATE_VERSION, 0).await;
        // c links to itself: ignored.
        link(&db, c, c, LOCAL_ALTERNATE_VERSION, 0).await;
        // d ↔ e loop: the lower id (d) is the primary.
        link(&db, d, e, LINKED_ALTERNATE_VERSION, 0).await;
        link(&db, e, d, LINKED_ALTERNATE_VERSION, 0).await;
        // q is a primary (s links under it) but still carries a stale
        // PrimaryVersionId of its own: promoted. r is the same (owner links
        // under it) but owned: left alone.
        link(&db, q, s, LOCAL_ALTERNATE_VERSION, 0).await;
        for (id, stale) in [(q, c), (r, c)] {
            sql::query(r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(guid_to_db(stale))
                .execute(db.writer())
                .await
                .expect("stale primary");
        }
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(r))
            .bind(guid_to_db(owner))
            .execute(db.writer())
            .await
            .expect("owner");
        link(&db, r, owner, LOCAL_ALTERNATE_VERSION, 1).await;

        let (repaired, promoted) = repair_alternate_version_links(&db).await.expect("repair");
        let key = |id: Uuid| id.as_simple().to_string();
        assert_eq!(
            primary_and_key(&db, a).await,
            (Some(guid_to_db(p)), Some(key(p)))
        );
        assert_eq!(
            primary_and_key(&db, b).await,
            (Some(guid_to_db(p)), Some(key(p))),
            "b resolves through a to p"
        );
        assert_eq!(primary_and_key(&db, c).await.0, None, "self-link ignored");
        assert_eq!(
            primary_and_key(&db, e).await,
            (Some(guid_to_db(d)), Some(key(d))),
            "loop keeps the lowest id"
        );
        assert_eq!(primary_and_key(&db, d).await.0, None);
        assert_eq!(
            primary_and_key(&db, q).await,
            (None, Some(key(q))),
            "a primary marked as a version is promoted"
        );
        assert_eq!(
            primary_and_key(&db, r).await.0,
            Some(guid_to_db(c)),
            "an owned primary is left for the owner repair"
        );
        // a, b, e, s and r's child (owner) repaired; q promoted.
        assert_eq!((repaired, promoted), (5, 1));
        assert_eq!(
            repair_alternate_version_links(&db).await.expect("again"),
            (0, 0)
        );
    }

    /// `Guid.CompareTo` orders by the signed int/short/short fields first.
    #[test]
    fn dotnet_guid_order_is_by_field_not_by_string() {
        let low = Uuid::parse_str("7fffffff-0000-0000-0000-000000000000").expect("uuid");
        let high = Uuid::parse_str("80000000-0000-0000-0000-000000000000").expect("uuid");
        // 0x80000000 is negative as an int, so .NET sorts it first.
        assert_eq!(dotnet_guid_cmp(high, low), std::cmp::Ordering::Less);
        assert_eq!(dotnet_guid_cmp(low, low), std::cmp::Ordering::Equal);
    }

    /// 12.1 `StripEmbeddedLinkedChildren`: the three dead keys go, everything
    /// else in the blob stays, invalid JSON is untouched, and the pass runs once.
    #[tokio::test]
    async fn embedded_linked_children_keys_are_stripped_once() {
        let db = test_db().await;
        let (a, b, c) = (
            Uuid::from_u128(0x21),
            Uuid::from_u128(0x22),
            Uuid::from_u128(0x23),
        );
        seed_named_item(&db, a, BaseItemKind::Playlist, "P").await;
        seed_named_item(&db, b, BaseItemKind::Movie, "M").await;
        seed_named_item(&db, c, BaseItemKind::Movie, "N").await;
        set_data(
            &db,
            a,
            r#"{"OpenAccess":true,"LinkedChildren":[{"Type":"Manual"}],"ExtraIds":["x"],"SupportsExternalTransfer":false}"#,
        )
        .await;
        set_data(&db, b, r#"{"Overview":"kept"}"#).await;
        sql::query(r#"UPDATE "BaseItems" SET "Data" = '{not json' WHERE "Id" = ?1"#)
            .bind(guid_to_db(c))
            .execute(db.writer())
            .await
            .expect("bad json");

        assert_eq!(strip_embedded_linked_children(&db).await.expect("strip"), 1);
        let data = |id: Uuid| {
            let db = db.clone();
            async move {
                sql::query_scalar::<String>(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                    .bind(guid_to_db(id))
                    .fetch_one(db.pool())
                    .await
                    .expect("data")
            }
        };
        assert_eq!(data(a).await, r#"{"OpenAccess":true}"#);
        assert_eq!(data(b).await, r#"{"Overview":"kept"}"#);
        assert_eq!(data(c).await, "{not json");
        assert_eq!(strip_embedded_linked_children(&db).await.expect("again"), 0);
    }

    /// The JSON on a 12.0 database is frozen: an emptied playlist must stay
    /// empty, however much stale JSON it still carries. A Ferrofin-native
    /// database (no record) never imports either.
    #[tokio::test]
    async fn membership_is_never_imported_for_12_0_or_native_databases() {
        for record in [Some("12.0.0"), None] {
            let db = test_db().await;
            if let Some(generation) = record {
                db.record_adoption(generation).await.expect("record");
            }
            let (playlist, a) = (Uuid::new_v4(), Uuid::new_v4());
            seed_named_item(&db, playlist, BaseItemKind::Playlist, "P").await;
            seed_item(&db, a, BaseItemKind::Movie).await;
            set_data(
                &db,
                playlist,
                &format!(
                    r#"{{"LinkedChildren":[{{"Type":"Manual","ItemId":"{}"}}]}}"#,
                    a.simple()
                ),
            )
            .await;
            for _ in 0..2 {
                assert_eq!(
                    import_membership_once(&db, &VirtualPathExpander::identity())
                        .await
                        .expect("import"),
                    0
                );
                assert!(links(&db).await.is_empty(), "record {record:?}");
            }
        }
    }

    #[tokio::test]
    async fn orphaned_extras_owned_by_the_placeholder_are_deleted_once() {
        let db = test_db().await;
        let extra = Uuid::new_v4();
        seed_item(&db, extra, BaseItemKind::Trailer).await;
        let child = Uuid::new_v4();
        let user = Uuid::new_v4();
        seed_item(&db, child, BaseItemKind::Video).await;
        crate::test_support::seed_user(&db, user).await;
        for item in [extra, child] {
            crate::test_support::seed_user_data(&db, user, item, true, None).await;
        }
        sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(child))
            .bind(guid_to_db(extra))
            .execute(db.writer())
            .await
            .unwrap();
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(extra))
            .bind(PLACEHOLDER_ID)
            .execute(db.writer())
            .await
            .expect("own");
        assert_eq!(cleanup_orphaned_extras(&db).await.expect("cleanup"), 1);
        let left: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(extra))
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(left, 0);
        assert_eq!(cleanup_orphaned_extras(&db).await.expect("again"), 0);
        let kept: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1 AND "Played" = 1"#,
        )
        .bind(PLACEHOLDER_ID)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(kept, 2, "history survives for the extra and its descendant");
    }

    /// Records each `DeleteExternalItemFiles` call's id, media path and
    /// containing folder.
    #[derive(Default)]
    struct RecordingExternalData {
        calls: std::sync::Mutex<Vec<(Uuid, String, String)>>,
    }

    impl RecordingExternalData {
        /// The calls so far, sorted by id.
        fn sorted(&self) -> Vec<(Uuid, String, String)> {
            let mut calls = self.calls.lock().expect("lock").clone();
            calls.sort();
            calls
        }
    }

    #[async_trait::async_trait]
    impl ferrofin_traits::system::ExternalDataManager for RecordingExternalData {
        async fn delete_external_item_data(
            &self,
            _item_id: Uuid,
            _media: ferrofin_traits::system::MediaLocation<'_>,
        ) -> Result<(), ServiceError> {
            unimplemented!("a delete only removes the files")
        }

        async fn delete_external_item_files(
            &self,
            item_id: Uuid,
            media: ferrofin_traits::system::MediaLocation<'_>,
        ) -> Result<(), ServiceError> {
            self.calls.lock().expect("lock").push((
                item_id,
                media.path.to_owned(),
                media.containing_folder.to_owned(),
            ));
            Ok(())
        }
    }

    /// A cleanup over the test directories under `root`, recording its
    /// extracted-data deletes.
    fn recording_cleanup(root: &Path) -> (ItemDataCleanup, std::sync::Arc<RecordingExternalData>) {
        let cleanup = ItemDataCleanup::new(crate::app_paths::test_paths(root));
        let external = std::sync::Arc::new(RecordingExternalData::default());
        cleanup.set_external_data(external.clone());
        (cleanup, external)
    }

    /// `id`'s own art folder (`{metadata}/library/{xx}/{idN}`) under `root`'s
    /// test directories, written with a file.
    fn planted_art_folder(root: &Path, id: Uuid) -> PathBuf {
        let art = root.join("program/metadata/library");
        let folder = crate::item_folders::item_art_folders(&art, id)[0].clone();
        std::fs::create_dir_all(&folder).expect("art folder");
        std::fs::write(folder.join("poster.jpg"), b"x").expect("poster");
        folder
    }

    async fn set_parent(db: &Database, id: Uuid, parent: Uuid) {
        sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(guid_to_db(parent))
            .execute(db.writer())
            .await
            .expect("parent");
    }

    async fn own_by_placeholder(db: &Database, id: Uuid) {
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(PLACEHOLDER_ID)
            .execute(db.writer())
            .await
            .expect("own");
    }

    /// The rows the boot repairs delete (gl-420) lose their metadata folders
    /// and extracted data later in the boot, as upstream's
    /// `DeleteItemsUnsafeFast` removes them with the rows; the trickplay
    /// folder beside a path duplicate's media is the keeper's and stays.
    #[tokio::test]
    async fn deleted_rows_lose_their_folders_and_the_keepers_trickplay_beside_the_media_stays() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db = test_db().await;
        let [extra, live, keeper, dup] = [(); 4].map(|()| Uuid::new_v4());
        // A child of each, which the delete takes with it (the keeper's stays).
        let [extra_child, keeper_child, dup_child] = [(); 3].map(|()| Uuid::new_v4());
        seed_item(&db, extra, BaseItemKind::Trailer).await;
        for id in [live, keeper, dup] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        for (child, parent) in [
            (extra_child, extra),
            (keeper_child, keeper),
            (dup_child, dup),
        ] {
            seed_item(&db, child, BaseItemKind::Video).await;
            set_parent(&db, child, parent).await;
        }
        // An extra whose owner 0032 re-pointed at the placeholder.
        set_path(&db, extra, "/m/film/trailer.mkv").await;
        own_by_placeholder(&db, extra).await;
        set_path(&db, live, "/m/film/film.mkv").await;
        // Two rows at one path, both with a child: the newer is the keeper.
        for (id, created) in [
            (keeper, "2026-02-01 00:00:00"),
            (dup, "2026-01-01 00:00:00"),
        ] {
            set_path(&db, id, "/m/dup/dup.mkv").await;
            sql::query(r#"UPDATE "BaseItems" SET "DateCreated" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(created)
                .execute(db.writer())
                .await
                .expect("created");
        }
        let all = [
            extra,
            extra_child,
            live,
            keeper,
            keeper_child,
            dup,
            dup_child,
        ];
        let folders: Vec<PathBuf> = all
            .into_iter()
            .map(|id| planted_art_folder(tmp.path(), id))
            .collect();

        assert_eq!(cleanup_orphaned_extras(&db).await.expect("extras"), 1);
        assert!(fix_owner_id_relationships(&db).await.expect("owners") >= 1);
        assert!(
            folders.iter().all(|f| f.exists()),
            "nothing goes before the boot cleans up"
        );

        let (cleanup, external) = recording_cleanup(tmp.path());
        assert_eq!(
            cleanup_deleted_item_data(&db, &cleanup)
                .await
                .expect("cleanup"),
            4
        );
        let present: Vec<bool> = folders.iter().map(|f| f.exists()).collect();
        assert_eq!(
            present,
            [false, false, true, true, true, false, false],
            "{all:?}"
        );
        let mut expected = vec![
            // The extra's own trickplay folder beside its media goes.
            (
                extra,
                "/m/film/trailer.mkv".to_owned(),
                "/m/film".to_owned(),
            ),
            (extra_child, String::new(), String::new()),
            // The duplicate's is the keeper's: only its id-keyed data goes.
            (dup, String::new(), String::new()),
            (dup_child, String::new(), String::new()),
        ];
        expected.sort();
        assert_eq!(external.sorted(), expected);
        assert_eq!(
            cleanup_deleted_item_data(&db, &cleanup)
                .await
                .expect("again"),
            0,
            "the note is cleared"
        );
    }

    /// The stale `Video` row [`reunite_split_versions`] folds into its
    /// standalone twin loses its own folders; the twin, at the same path,
    /// keeps its own and the trickplay folder beside the media.
    #[tokio::test]
    async fn a_reunited_versions_stale_row_loses_its_folders() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db = test_db().await;
        let [primary, stale, twin] = [(); 3].map(|()| Uuid::new_v4());
        seed_item(&db, primary, BaseItemKind::Movie).await;
        seed_item(&db, stale, BaseItemKind::Video).await;
        seed_item(&db, twin, BaseItemKind::Movie).await;
        set_path(&db, primary, "/m/arc/Arc - 2160p.mkv").await;
        for id in [stale, twin] {
            set_path(&db, id, "/m/arc/Arc - 480p.mkv").await;
        }
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(stale))
            .bind(guid_to_db(primary))
            .execute(db.writer())
            .await
            .expect("own");
        let (stale_art, twin_art) = (
            planted_art_folder(tmp.path(), stale),
            planted_art_folder(tmp.path(), twin),
        );
        assert_eq!(reunite_split_versions(&db).await.expect("reunite"), 1);

        let (cleanup, external) = recording_cleanup(tmp.path());
        assert_eq!(
            cleanup_deleted_item_data(&db, &cleanup)
                .await
                .expect("cleanup"),
            1
        );
        assert!(!stale_art.exists() && twin_art.exists());
        assert_eq!(external.sorted(), [(stale, String::new(), String::new())]);
    }

    /// A disc rip's trickplay folder is inside its own folder, so the noted
    /// row keeps the `Data` that says it is one; and a note that cannot be
    /// read is replaced, not a failed boot.
    #[tokio::test]
    async fn a_noted_disc_rip_is_cleaned_inside_its_folder_and_a_bad_note_is_replaced() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db = test_db().await;
        db.meta_set(DELETED_ROWS_KEY, "not json")
            .await
            .expect("bad note");
        let extra = Uuid::new_v4();
        seed_item(&db, extra, BaseItemKind::Trailer).await;
        set_path(&db, extra, "/m/film/Making.Of").await;
        set_data(&db, extra, r#"{"VideoType":"Dvd"}"#).await;
        own_by_placeholder(&db, extra).await;
        assert_eq!(cleanup_orphaned_extras(&db).await.expect("extras"), 1);

        let (cleanup, external) = recording_cleanup(tmp.path());
        assert_eq!(
            cleanup_deleted_item_data(&db, &cleanup)
                .await
                .expect("cleanup"),
            1
        );
        let rip = "/m/film/Making.Of".to_owned();
        assert_eq!(external.sorted(), [(extra, rip.clone(), rip)]);
    }

    #[tokio::test]
    async fn a_noted_row_stored_again_keeps_its_folders() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db = test_db().await;
        let extra = Uuid::new_v4();
        seed_item(&db, extra, BaseItemKind::Trailer).await;
        own_by_placeholder(&db, extra).await;
        let folder = planted_art_folder(tmp.path(), extra);
        assert_eq!(cleanup_orphaned_extras(&db).await.expect("extras"), 1);
        // The previous version, still running, saves the item again.
        seed_item(&db, extra, BaseItemKind::Trailer).await;

        let (cleanup, external) = recording_cleanup(tmp.path());
        assert_eq!(
            cleanup_deleted_item_data(&db, &cleanup)
                .await
                .expect("cleanup"),
            0
        );
        assert!(folder.exists());
        assert!(external.calls.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn owner_id_relationships_are_repaired_like_upstream() {
        let db = test_db().await;
        let (keeper, dup, movie, owned_movie, extra, primary, alt) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for id in [keeper, dup, movie, owned_movie, primary, alt] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        seed_item(&db, extra, BaseItemKind::Trailer).await;
        // Step 1: two rows share a path; the one with a child is the keeper.
        set_path(&db, keeper, "/m/same.mkv").await;
        set_path(&db, dup, "/m/same.mkv").await;
        sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(extra))
            .bind(guid_to_db(keeper))
            .execute(db.writer())
            .await
            .expect("child");
        // Step 2: a movie owned by another movie is not an extra — unowned.
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(owned_movie))
            .bind(guid_to_db(movie))
            .execute(db.writer())
            .await
            .expect("own");
        // Step 3: an extra whose owner is gone is re-attached by directory.
        set_path(&db, movie, "/m/film/film.mkv").await;
        set_path(&db, extra, "/m/film/trailer.mkv").await;
        let gone = Uuid::new_v4();
        seed_item(&db, gone, BaseItemKind::Movie).await;
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2, "ExtraType" = 1 WHERE "Id" = ?1"#)
            .bind(guid_to_db(extra))
            .bind(guid_to_db(gone))
            .execute(db.writer())
            .await
            .expect("orphan");
        sql::query("PRAGMA foreign_keys = OFF")
            .execute(db.writer())
            .await
            .expect("fk off");
        sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(gone))
            .execute(db.writer())
            .await
            .expect("delete owner");
        sql::query("PRAGMA foreign_keys = ON")
            .execute(db.writer())
            .await
            .expect("fk on");
        // Step 4: a version link whose child has no pointer yet.
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, 0, ?2, 3)"#,
        )
        .bind(guid_to_db(primary))
        .bind(guid_to_db(alt))
        .execute(db.writer())
        .await
        .expect("link");

        let touched = fix_owner_id_relationships(&db).await.expect("repair");
        assert!(touched >= 4, "{touched}");
        assert!(exists(&db, keeper).await && !exists(&db, dup).await);
        assert_eq!(owner_of(&db, owned_movie).await, None);
        assert_eq!(owner_of(&db, extra).await, Some(guid_to_db(movie)));
        let pointer: Option<String> =
            sql::query_scalar(r#"SELECT "PrimaryVersionId" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(alt))
                .fetch_one(db.pool())
                .await
                .expect("pointer");
        assert_eq!(pointer, Some(guid_to_db(primary)));
        assert_eq!(fix_owner_id_relationships(&db).await.expect("again"), 0);
    }

    /// Upstream re-attaches an orphaned extra to the lowest-Id video whose path
    /// starts with the extra's directory, literally and ignoring case
    /// (`StartsWith(dir, OrdinalIgnoreCase)`); an extra with no directory is
    /// left unowned.
    #[tokio::test]
    async fn orphaned_extras_find_their_directory_literally_in_any_case() {
        let db = test_db().await;
        // The decoy sorts first: an `_` read as a wildcard would pick it. Of
        // the two movies in `/m/A_B`, the lower Id is inserted second, so the
        // order comes from the Ids, not from the rows.
        let decoy = Uuid::from_u128(0x0100);
        let underscored_later = Uuid::from_u128(u128::MAX - 1);
        let underscored = Uuid::from_u128(u128::MAX - 10);
        let accented = Uuid::from_u128(u128::MAX - 2);
        let long_s = Uuid::from_u128(u128::MAX - 3);
        for (id, path) in [
            (decoy, "/m/AxB/film.mkv"),
            (underscored_later, "/m/A_B/film 2160p.mkv"),
            (underscored, "/m/A_B/film.mkv"),
            (accented, "/m/ÉTÉ/film.mkv"),
            (long_s, "/m/ſtar/film.mkv"),
        ] {
            seed_item(&db, id, BaseItemKind::Movie).await;
            set_path(&db, id, path).await;
        }
        let (in_underscored, also_in_underscored, in_accented, in_star, no_directory, no_path) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let in_long_s = Uuid::new_v4();
        let gone = Uuid::new_v4();
        seed_item(&db, gone, BaseItemKind::Movie).await;
        for (id, path) in [
            (in_underscored, "/m/A_B/trailer.mkv"),
            (also_in_underscored, "/m/A_B/teaser.mkv"),
            (in_accented, "/m/été/trailer.mkv"),
            (in_star, "/m/star/trailer.mkv"),
            (in_long_s, "/m/ſtar/trailer.mkv"),
            (no_directory, "trailer.mkv"),
            (no_path, ""),
        ] {
            seed_item(&db, id, BaseItemKind::Trailer).await;
            set_path(&db, id, path).await;
            sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2, "ExtraType" = 1 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(guid_to_db(gone))
                .execute(db.writer())
                .await
                .expect("orphan");
        }
        sql::query("PRAGMA foreign_keys = OFF")
            .execute(db.writer())
            .await
            .expect("fk off");
        sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(gone))
            .execute(db.writer())
            .await
            .expect("delete owner");
        sql::query("PRAGMA foreign_keys = ON")
            .execute(db.writer())
            .await
            .expect("fk on");

        fix_owner_id_relationships(&db).await.expect("repair");
        assert_eq!(
            owner_of(&db, in_underscored).await,
            Some(guid_to_db(underscored))
        );
        assert_eq!(
            owner_of(&db, also_in_underscored).await,
            Some(guid_to_db(underscored))
        );
        assert_eq!(owner_of(&db, in_accented).await, Some(guid_to_db(accented)));
        // `OrdinalIgnoreCase` keeps the long s: `/m/ſtar` is not `/m/star`.
        assert_eq!(owner_of(&db, in_star).await, None);
        assert_eq!(owner_of(&db, in_long_s).await, Some(guid_to_db(long_s)));
        assert_eq!(owner_of(&db, no_directory).await, None);
        // `string.IsNullOrEmpty(extra.Path)`: skipped, its owner untouched.
        assert_eq!(owner_of(&db, no_path).await, Some(guid_to_db(gone)));
    }

    #[tokio::test]
    async fn version_links_are_backfilled_from_primary_version_id_once() {
        let db = test_db().await;
        let (primary, local, merged, linked, already) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for id in [primary, local, merged, linked, already] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        set_path(&db, primary, "/m/film/film 1080p.mkv").await;
        set_path(&db, local, "/m/film/film 2160p.mkv").await;
        // A merge in the same folder is still a merge.
        set_path(&db, merged, "/m/film/film 720p.mkv").await;
        set_path(&db, linked, "/m/other/film.mkv").await;
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(local))
            .bind(guid_to_db(primary))
            .execute(db.writer())
            .await
            .expect("owner");
        for id in [local, merged, linked, already] {
            sql::query(r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(guid_to_db(primary))
                .execute(db.writer())
                .await
                .expect("pointer");
        }
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, 0, ?2, 3)"#,
        )
        .bind(guid_to_db(primary))
        .bind(guid_to_db(already))
        .execute(db.writer())
        .await
        .expect("existing");

        assert_eq!(
            backfill_alternate_version_links(&db)
                .await
                .expect("backfill"),
            3
        );
        let mut got: Vec<(String, i64)> = links(&db)
            .await
            .into_iter()
            .map(|(_, c, t, _)| (c, t))
            .collect();
        got.sort();
        let mut want = vec![
            (guid_to_db(already), 3),
            (guid_to_db(local), 2),
            (guid_to_db(merged), 3),
            (guid_to_db(linked), 3),
        ];
        want.sort();
        assert_eq!(got, want);
        assert_eq!(
            backfill_alternate_version_links(&db).await.expect("again"),
            0
        );
    }

    #[tokio::test]
    async fn case_only_duplicate_artists_fold_onto_the_keeper_once() {
        let db = test_db().await;
        let (keeper, dup, album, listener) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_named_item(&db, keeper, BaseItemKind::MusicArtist, "Gojira").await;
        seed_named_item(&db, dup, BaseItemKind::MusicArtist, "GOJIRA").await;
        seed_named_item(&db, album, BaseItemKind::MusicAlbum, "Magma").await;
        // The keeper is the one with a child.
        sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(album))
            .bind(guid_to_db(keeper))
            .execute(db.writer())
            .await
            .expect("child");
        crate::test_support::seed_user(&db, listener).await;
        for (item, key) in [(dup, "a"), (dup, "b"), (keeper, "a")] {
            sql::query(
                r#"INSERT INTO "UserData" ("UserId", "ItemId", "CustomDataKey", "Played",
                       "IsFavorite", "PlayCount", "PlaybackPositionTicks")
                   VALUES (?1, ?2, ?3, 1, 0, 1, 0)"#,
            )
            .bind(guid_to_db(listener))
            .bind(guid_to_db(item))
            .bind(key)
            .execute(db.writer())
            .await
            .expect("user data");
        }
        assert_eq!(merge_duplicate_music_artists(&db).await.expect("merge"), 1);
        assert!(exists(&db, keeper).await && !exists(&db, dup).await);
        let keys: Vec<String> = sql::query_scalar(
            r#"SELECT "CustomDataKey" FROM "UserData" WHERE "ItemId" = ?1 ORDER BY 1"#,
        )
        .bind(guid_to_db(keeper))
        .fetch_all(db.pool())
        .await
        .expect("keys");
        assert_eq!(
            keys,
            vec!["a".to_owned(), "b".to_owned()],
            "keeper's row wins a collision"
        );
        assert_eq!(merge_duplicate_music_artists(&db).await.expect("again"), 0);
    }

    #[tokio::test]
    async fn case_only_duplicate_people_rows_fold_their_map_entries() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let (keeper, dup) = (guid_to_db(Uuid::new_v4()), guid_to_db(Uuid::new_v4()));
        for (id, name) in [(&keeper, "Alice Parity"), (&dup, "alice parity")] {
            sql::query(
                r#"INSERT INTO "Peoples" ("Id", "Name", "PersonType") VALUES (?1, ?2, 'Actor')"#,
            )
            .bind(id)
            .bind(name)
            .execute(db.writer())
            .await
            .expect("person");
        }
        for (person, role) in [(&keeper, "Lead"), (&dup, "Lead"), (&dup, "Cameo")] {
            sql::query(
                r#"INSERT INTO "PeopleBaseItemMap" ("ItemId", "PeopleId", "Role") VALUES (?1, ?2, ?3)"#,
            )
            .bind(guid_to_db(movie))
            .bind(person)
            .bind(role)
            .execute(db.writer())
            .await
            .expect("map");
        }
        assert_eq!(merge_duplicate_people(&db).await.expect("merge"), 1);
        let roles: Vec<(String, String)> =
            sql::query_as(r#"SELECT "PeopleId", "Role" FROM "PeopleBaseItemMap" ORDER BY "Role""#)
                .fetch_all(db.pool())
                .await
                .expect("roles");
        // The dup had more map rows, so it is the keeper; the colliding Lead
        // row of the other one was dropped, its id is gone.
        assert_eq!(
            roles,
            vec![
                (dup.clone(), "Cameo".to_owned()),
                (dup.clone(), "Lead".to_owned())
            ]
        );
        let left: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "Peoples""#)
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(left, 1);
        assert_eq!(merge_duplicate_people(&db).await.expect("again"), 0);
    }

    /// The user every harmonize test plays as (upstream's `_userId`).
    const HARMONIZE_USER: Uuid = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);

    /// One `UserData` row of a harmonize test — upstream's `Row` helper
    /// (`HarmonizeConflictingUserDataTests.cs:113-127`) plus the columns
    /// it leaves at their defaults.
    #[derive(Clone, Copy, Default)]
    struct Play<'a> {
        key: &'a str,
        last_played: Option<(i32, u32, u32)>,
        count: i32,
        position: i64,
        played: bool,
        favorite: bool,
        audio: Option<i32>,
        subtitle: Option<i32>,
        likes: Option<bool>,
        rating: Option<f64>,
        retention: Option<(i32, u32, u32)>,
    }

    fn day((y, m, d): (i32, u32, u32)) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        chrono::Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap()
    }

    /// Inserts `play` for [`HARMONIZE_USER`] on the item stored as `item`.
    async fn insert_play(db: &Database, item: &str, play: Play<'_>) {
        insert_play_as(db, item, HARMONIZE_USER, play).await;
    }

    /// Inserts `play` for `user` on the item stored as `item`.
    async fn insert_play_as(db: &Database, item: &str, user: Uuid, play: Play<'_>) {
        sql::query(
            r#"INSERT INTO "UserData"
               ("ItemId", "UserId", "CustomDataKey", "AudioStreamIndex", "IsFavorite",
                "LastPlayedDate", "Likes", "PlayCount", "PlaybackPositionTicks", "Played",
                "Rating", "RetentionDate", "SubtitleStreamIndex")
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"#,
        )
        .bind(item)
        .bind(guid_to_db(user))
        .bind(play.key)
        .bind(play.audio)
        .bind(play.favorite)
        .bind(opt_datetime_to_db(play.last_played.map(day)))
        .bind(play.likes)
        .bind(play.count)
        .bind(play.position)
        .bind(play.played)
        .bind(play.rating)
        .bind(opt_datetime_to_db(play.retention.map(day)))
        .bind(play.subtitle)
        .execute(db.writer())
        .await
        .expect("insert user data");
    }

    /// The rows stored on `item`, by `CustomDataKey`.
    async fn plays(db: &Database, item: &str) -> Vec<UserDataEntity> {
        sql::query_as(r#"SELECT * FROM "UserData" WHERE "ItemId" = ?1 ORDER BY "CustomDataKey""#)
            .bind(item)
            .fetch_all(db.pool())
            .await
            .expect("user data")
    }

    /// Overwrites the stored `LastPlayedDate` text of `item`'s `key` row — a
    /// date as another writer formats it.
    async fn set_date_text(db: &Database, item: &str, key: &str, text: &str) {
        sql::query(
            r#"UPDATE "UserData" SET "LastPlayedDate" = ?3
               WHERE "ItemId" = ?1 AND "CustomDataKey" = ?2"#,
        )
        .bind(item)
        .bind(key)
        .bind(text)
        .execute(db.writer())
        .await
        .expect("date text");
    }

    /// The stored `LastPlayedDate` texts of `item`'s rows, by key.
    async fn date_texts(db: &Database, item: &str) -> Vec<Option<String>> {
        sql::query_scalar(
            r#"SELECT "LastPlayedDate" FROM "UserData" WHERE "ItemId" = ?1
               ORDER BY "CustomDataKey""#,
        )
        .bind(item)
        .fetch_all(db.pool())
        .await
        .expect("date texts")
    }

    /// A migrated file-backed database `name` in `dir`.
    async fn open_file_db(dir: &std::path::Path, name: &str) -> Database {
        let url = format!("sqlite://{}", dir.join(name).display());
        let db = Database::connect(&url).await.unwrap();
        db.run_migrations().await.unwrap();
        db
    }

    /// A user and one stored item per id, the ids as stored.
    async fn seed_harmonize(db: &Database, items: &[Uuid]) -> Vec<String> {
        seed_user(db, HARMONIZE_USER).await;
        let mut stored = Vec::with_capacity(items.len());
        for &item in items {
            seed_item(db, item, BaseItemKind::Folder).await;
            stored.push(guid_to_db(item));
        }
        stored
    }

    /// Upstream's two rows of one item from two eras of itself.
    const RECENT: Play<'static> = Play {
        key: "497698",
        last_played: Some((2023, 8, 14)),
        count: 9,
        position: 0,
        played: true,
        favorite: false,
        audio: None,
        subtitle: None,
        likes: None,
        rating: None,
        retention: None,
    };
    const FOSSIL: Play<'static> = Play {
        key: "tt3480822",
        last_played: Some((2021, 12, 31)),
        count: 7,
        position: 490,
        played: false,
        ..RECENT
    };

    /// `Perform_ConflictingRows_CollapsesToMostRecentPlay`: both rows of the
    /// conflicting item end as the most recent play; an item whose rows
    /// already agree is untouched.
    #[tokio::test]
    async fn harmonize_collapses_conflicting_rows_to_the_most_recent_play() {
        let db = test_db().await;
        let ids = seed_harmonize(
            &db,
            &[
                Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa),
                Uuid::from_u128(0xbbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb),
            ],
        )
        .await;
        insert_play(&db, &ids[0], RECENT).await;
        insert_play(&db, &ids[0], FOSSIL).await;
        let agreed = Play {
            key: "121",
            last_played: Some((2022, 1, 1)),
            count: 2,
            position: 77,
            ..RECENT
        };
        insert_play(&db, &ids[1], agreed).await;
        insert_play(
            &db,
            &ids[1],
            Play {
                key: "tt0167261",
                ..agreed
            },
        )
        .await;

        assert_eq!(harmonize_conflicting_user_data(&db).await.unwrap(), 1);

        let rows = plays(&db, &ids[0]).await;
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert!(row.played);
            assert_eq!(row.playback_position_ticks, 0);
            assert_eq!(row.play_count, 9);
        }
        assert!(
            plays(&db, &ids[1])
                .await
                .iter()
                .all(|row| row.playback_position_ticks == 77)
        );
    }

    /// `Perform_DetachedRows_AreLeftAlone`: rows on the placeholder item
    /// belong to no item, so they keep their state for the next item that
    /// claims one of their keys — and so does the retention snapshot beside
    /// them.
    #[tokio::test]
    async fn harmonize_leaves_detached_rows_and_retention_snapshots_alone() {
        // No hex letters: the placeholder compares equal however a database
        // cases its GUIDs.
        assert!(!PLACEHOLDER_ID.bytes().any(|b| b.is_ascii_alphabetic()));
        let db = test_db().await;
        seed_harmonize(&db, &[]).await;
        insert_play(&db, PLACEHOLDER_ID, RECENT).await;
        insert_play(&db, PLACEHOLDER_ID, FOSSIL).await;
        let snapshot = r#"SELECT "ItemId", "CustomDataKey", "PlayCount",
                 "PlaybackPositionTicks", "Played", "LastPlayedDate"
               FROM "FerrofinUserDataRetentionSnapshots""#;
        sql::query(
            r#"INSERT INTO "FerrofinUserDataRetentionSnapshots"
               ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "LastPlayedDate",
                "PlayCount", "PlaybackPositionTicks", "Played", "RetentionDate")
               VALUES ('AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA', ?1, 'tt3480822', 0,
                       '2021-12-31 00:00:00.0000000', 7, 490, 0,
                       '2026-01-01 00:00:00.0000000')"#,
        )
        .bind(guid_to_db(HARMONIZE_USER))
        .execute(db.writer())
        .await
        .unwrap();
        let before: Vec<(String, String, i64, i64, bool, String)> =
            sql::query_as(snapshot).fetch_all(db.pool()).await.unwrap();

        assert_eq!(harmonize_conflicting_user_data(&db).await.unwrap(), 0);

        let rows = plays(&db, PLACEHOLDER_ID).await;
        assert_eq!(rows[0].playback_position_ticks, 0);
        assert_eq!(rows[1].playback_position_ticks, 490);
        let after: Vec<(String, String, i64, i64, bool, String)> =
            sql::query_as(snapshot).fetch_all(db.pool()).await.unwrap();
        assert_eq!(after, before);
    }

    /// The repair runs once (from [`run_all`] here): a second call writes
    /// nothing, even over a conflict that appeared since — the scan's folds
    /// are not this pass's business.
    #[tokio::test]
    async fn harmonize_runs_once() {
        let db = test_db().await;
        let ids = seed_harmonize(&db, &[Uuid::from_u128(0xaaaa), Uuid::from_u128(0xbbbb)]).await;
        insert_play(&db, &ids[0], RECENT).await;
        insert_play(&db, &ids[0], FOSSIL).await;
        run_all(&db, &VirtualPathExpander::identity())
            .await
            .unwrap();
        assert!(db.meta_get(HARMONIZE_KEY).await.unwrap().is_some());
        assert_eq!(plays(&db, &ids[0]).await[1].play_count, 9);

        insert_play(&db, &ids[1], RECENT).await;
        insert_play(&db, &ids[1], FOSSIL).await;
        assert_eq!(harmonize_conflicting_user_data(&db).await.unwrap(), 0);
        let untouched = plays(&db, &ids[1]).await;
        assert_eq!((untouched[0].play_count, untouched[1].play_count), (9, 7));
    }

    /// With date, count and position equal, the lower `CustomDataKey` wins —
    /// Ferrofin's tiebreak, so the result never depends on row order.
    #[rstest::rstest]
    #[case::lower_key_favorite(true, false, true)]
    #[case::lower_key_not_favorite(false, true, false)]
    #[tokio::test]
    async fn harmonize_ties_go_to_the_lower_custom_data_key(
        #[case] lower: bool,
        #[case] higher: bool,
        #[case] expected: bool,
    ) {
        let db = test_db().await;
        let ids = seed_harmonize(&db, &[Uuid::from_u128(0xaaaa)]).await;
        insert_play(
            &db,
            &ids[0],
            Play {
                key: "tt3480822",
                favorite: higher,
                ..RECENT
            },
        )
        .await;
        insert_play(
            &db,
            &ids[0],
            Play {
                favorite: lower,
                ..RECENT
            },
        )
        .await;

        assert_eq!(harmonize_conflicting_user_data(&db).await.unwrap(), 1);

        assert!(
            plays(&db, &ids[0])
                .await
                .iter()
                .all(|row| row.is_favorite == expected)
        );
    }

    /// A dated play beats an undated one however often that was played; the
    /// losers take exactly the nine played-state columns and keep their key
    /// and `RetentionDate`.
    #[tokio::test]
    async fn harmonize_copies_the_nine_columns_of_the_dated_winner() {
        let db = test_db().await;
        let ids = seed_harmonize(&db, &[Uuid::from_u128(0xaaaa)]).await;
        let winner = Play {
            key: "tt0167261",
            last_played: Some((2020, 5, 1)),
            count: 1,
            position: 300,
            played: false,
            favorite: true,
            audio: Some(2),
            subtitle: Some(3),
            likes: Some(true),
            rating: Some(8.0),
            retention: None,
        };
        insert_play(&db, &ids[0], winner).await;
        insert_play(
            &db,
            &ids[0],
            Play {
                key: "121",
                count: 50,
                played: true,
                retention: Some((2026, 1, 1)),
                ..Play::default()
            },
        )
        .await;

        assert_eq!(harmonize_conflicting_user_data(&db).await.unwrap(), 1);

        let rows = plays(&db, &ids[0]).await;
        let kept = UserDataEntity {
            item_id: ids[0].clone(),
            user_id: guid_to_db(HARMONIZE_USER),
            custom_data_key: "tt0167261".to_owned(),
            audio_stream_index: Some(2),
            is_favorite: true,
            last_played_date: Some(day((2020, 5, 1))),
            likes: Some(true),
            play_count: 1,
            playback_position_ticks: 300,
            played: false,
            rating: Some(8.0),
            retention_date: None,
            subtitle_stream_index: Some(3),
        };
        assert_eq!(rows[1], kept, "the winner keeps its own values");
        let expected = UserDataEntity {
            custom_data_key: "121".to_owned(),
            retention_date: Some(day((2026, 1, 1))),
            ..kept
        };
        assert_eq!(rows[0], expected);
    }

    /// The winner's date is copied as stored: EF's trimmed text stays
    /// trimmed on every row, so the group agrees byte for byte and no longer
    /// conflicts (a resumed pass would otherwise count it again).
    #[rstest::rstest]
    #[case::whole_seconds("2023-08-14 00:00:00")]
    #[case::trimmed_fraction("2023-08-14 17:35:09.533")]
    #[tokio::test]
    async fn harmonize_copies_the_winners_stored_date_text(#[case] text: &str) {
        let db = test_db().await;
        let ids = seed_harmonize(&db, &[Uuid::from_u128(0xaaaa)]).await;
        insert_play(&db, &ids[0], RECENT).await;
        insert_play(&db, &ids[0], FOSSIL).await;
        set_date_text(&db, &ids[0], RECENT.key, text).await;

        assert_eq!(harmonize_conflicting_user_data(&db).await.unwrap(), 1);

        assert_eq!(
            date_texts(&db, &ids[0]).await,
            [Some(text.to_owned()), Some(text.to_owned())]
        );
        let found = conflicting_groups(&db, ("", ""), REPAIR_PARTITION)
            .await
            .unwrap();
        assert!(found.is_empty(), "{found:?}");
    }

    /// One instant written two ways — EF trims fraction zeros, Ferrofin
    /// wrote seven digits before 0050 — is no conflict: nothing is written (not even
    /// the other columns, which differ) and no snapshot is taken. Exact to
    /// the tick: dates one tick apart do conflict.
    #[rstest::rstest]
    #[case::trimmed_fraction("2026-05-14 17:35:09.533", "2026-05-14 17:35:09.5330000", false)]
    #[case::whole_seconds("2023-08-14 00:00:00", "2023-08-14 00:00:00.0000000", false)]
    #[case::same_text("2026-08-08 19:14:59.4740651", "2026-08-08 19:14:59.4740651", false)]
    #[case::one_tick_apart("2026-08-08 19:14:59.474065", "2026-08-08 19:14:59.4740651", true)]
    #[tokio::test]
    async fn harmonize_compares_dates_by_instant_not_by_text(
        #[case] ef: &str,
        #[case] ferrofin: &str,
        #[case] conflict: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let db = open_file_db(tmp.path(), "jellyfin.db").await;
        let ids = seed_harmonize(&db, &[Uuid::from_u128(0xaaaa)]).await;
        insert_play(&db, &ids[0], RECENT).await;
        insert_play(
            &db,
            &ids[0],
            Play {
                key: FOSSIL.key,
                likes: Some(true),
                ..RECENT
            },
        )
        .await;
        set_date_text(&db, &ids[0], RECENT.key, ef).await;
        set_date_text(&db, &ids[0], FOSSIL.key, ferrofin).await;
        let before = plays(&db, &ids[0]).await;

        let written = harmonize_conflicting_user_data(&db).await.unwrap();

        assert_eq!(written, usize::from(conflict));
        assert_eq!(
            tmp.path().join("jellyfin.db.pre-harmonize").exists(),
            conflict
        );
        if !conflict {
            assert_eq!(plays(&db, &ids[0]).await, before);
        }
    }

    /// Partitions commit one by one and the marker waits for the last: a
    /// pass that dies mid-way leaves the harmonized groups harmonized and
    /// the rest for the next boot, which finishes them. With one group per
    /// partition, a page boundary falls between two users of one item (the
    /// keyset's `"ItemId" = ?2 AND "UserId" > ?3` branch).
    #[tokio::test]
    async fn harmonize_resumes_after_a_failed_partition() {
        let db = test_db().await;
        let ids = seed_harmonize(
            &db,
            &[
                Uuid::from_u128(0x1000),
                Uuid::from_u128(0x2000),
                Uuid::from_u128(0x3000),
            ],
        )
        .await;
        let second = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
        crate::test_support::seed_named_user(&db, second, "second").await;
        for id in &ids {
            insert_play(&db, id, RECENT).await;
            insert_play(&db, id, FOSSIL).await;
        }
        insert_play_as(&db, &ids[0], second, RECENT).await;
        insert_play_as(&db, &ids[0], second, FOSSIL).await;
        let fossils = || async {
            sql::query_as::<(String, String)>(
                r#"SELECT "ItemId", "UserId" FROM "UserData" WHERE "PlayCount" = 7
                   ORDER BY "ItemId", "UserId""#,
            )
            .fetch_all(db.pool())
            .await
            .unwrap()
        };
        assert_eq!(fossils().await.len(), 4);
        sql::query(sql::AssertSqlSafe(format!(
            r#"CREATE TRIGGER "fail_last" BEFORE UPDATE ON "UserData"
               WHEN OLD."ItemId" = '{}' BEGIN SELECT RAISE(ABORT, 'boom'); END"#,
            ids[2]
        )))
        .execute(db.writer())
        .await
        .unwrap();

        assert!(harmonize_in_partitions(&db, 1).await.is_err());
        assert!(db.meta_get(HARMONIZE_KEY).await.unwrap().is_none());
        // Both users of the first item and the second item were harmonized;
        // only the failed partition's group is left.
        assert_eq!(
            fossils().await,
            [(ids[2].clone(), guid_to_db(HARMONIZE_USER))]
        );

        sql::query(r#"DROP TRIGGER "fail_last""#)
            .execute(db.writer())
            .await
            .unwrap();
        assert_eq!(harmonize_in_partitions(&db, 1).await.unwrap(), 1);
        assert!(db.meta_get(HARMONIZE_KEY).await.unwrap().is_some());
        let found = fossils().await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// A file-backed database is copied to `<db>.pre-harmonize` before a
    /// conflict is harmonized — the copy still holds the fossil's state —
    /// and not at all when there is none.
    #[tokio::test]
    async fn harmonize_snapshots_only_when_rows_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let quiet = open_file_db(tmp.path(), "quiet.db").await;
        let ids = seed_harmonize(&quiet, &[Uuid::from_u128(0xaaaa)]).await;
        insert_play(&quiet, &ids[0], RECENT).await;
        insert_play(
            &quiet,
            &ids[0],
            Play {
                key: "tt3480822",
                ..RECENT
            },
        )
        .await;
        assert_eq!(harmonize_conflicting_user_data(&quiet).await.unwrap(), 0);
        assert!(!tmp.path().join("quiet.db.pre-harmonize").exists());

        let db = open_file_db(tmp.path(), "jellyfin.db").await;
        let ids = seed_harmonize(&db, &[Uuid::from_u128(0xaaaa)]).await;
        insert_play(&db, &ids[0], RECENT).await;
        insert_play(&db, &ids[0], FOSSIL).await;
        assert_eq!(harmonize_conflicting_user_data(&db).await.unwrap(), 1);
        let backup = tmp.path().join("jellyfin.db.pre-harmonize");
        assert!(backup.is_file());
        let snapshot = ferrofin_db::test_support::open_sqlite_file(&backup).await;
        let fossil: i64 = sql::query_scalar(
            r#"SELECT "PlayCount" FROM "UserData" WHERE "ItemId" = ?1 AND "CustomDataKey" = ?2"#,
        )
        .bind(&ids[0])
        .bind(FOSSIL.key)
        .fetch_one(&snapshot)
        .await
        .unwrap();
        assert_eq!(fossil, 7, "the snapshot predates the writes");
        assert_eq!(plays(&db, &ids[0]).await[1].play_count, 9);
    }

    /// gl-597: a playlist an older Ferrofin created with no folder gets the
    /// one `CreatePlaylist` makes and the id its path derives, its entries,
    /// owner row and user data with it; of two with one name the older gets
    /// the plain folder. A playlist with a path is left alone, and a second
    /// boot does nothing.
    #[tokio::test]
    async fn a_playlist_with_no_folder_gets_one_and_the_id_its_path_derives() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_string_lossy().into_owned();
        let mode = IdDerivation::from_meta(Some("jellyfin-10.11.8"), Some(root.clone()));
        let playlists = format!("{root}/data/playlists");
        let (older, newer, adopted, track) = (
            Uuid::from_u128(0xB),
            Uuid::from_u128(0xA),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for id in [older, newer] {
            seed_named_item(&db, id, BaseItemKind::Playlist, "Mix").await;
        }
        seed_named_item(&db, adopted, BaseItemKind::Playlist, "Kept").await;
        set_path(&db, adopted, "%AppDataPath%/playlists/Kept").await;
        seed_item(&db, track, BaseItemKind::Audio).await;
        let owner = Uuid::new_v4();
        seed_user(&db, owner).await;
        seed_user_data(&db, owner, older, true, None).await;
        sql::query(
            r#"INSERT INTO "FerrofinPlaylists" ("PlaylistId", "OwnerUserId", "OpenAccess")
               VALUES (?1, ?2, 0)"#,
        )
        .bind(guid_to_db(older))
        .bind(guid_to_db(owner))
        .execute(db.writer())
        .await
        .expect("owner row");
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, 0, ?2, 0)"#,
        )
        .bind(guid_to_db(older))
        .bind(guid_to_db(track))
        .execute(db.writer())
        .await
        .expect("entry");

        let paths = VirtualPathExpander::from_paths(std::sync::Arc::new(
            crate::FerrofinServerApplicationPaths::new(
                &root,
                format!("{root}/log"),
                format!("{root}/config"),
                format!("{root}/cache"),
                format!("{root}/web"),
            ),
        ));
        let moved = rekey_pathless_playlists(&db, &mode, &playlists, &paths, None, None)
            .await
            .expect("repair");
        assert_eq!(moved, 2);

        let at = |id: Uuid| {
            let db = db.clone();
            async move {
                sql::query_scalar::<Option<String>>(
                    r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#,
                )
                .bind(guid_to_db(id))
                .fetch_optional(db.pool())
                .await
                .expect("path")
            }
        };
        for (old, folder) in [(older, "Mix"), (newer, "Mix1")] {
            let path = format!("{playlists}/{folder}");
            assert!(Path::new(&path).is_dir(), "{path} is made");
            let new = derive_item_id_with(&mode, BaseItemKind::Playlist, &path).expect("id");
            assert_eq!(
                at(new).await,
                Some(Some(format!("%AppDataPath%/playlists/{folder}"))),
                "{folder} is at its path, stored as `CreatePlaylist`'s save stores it"
            );
            assert_eq!(at(old).await, None, "and no longer at its old id");
        }
        let new = derive_item_id_with(&mode, BaseItemKind::Playlist, &format!("{playlists}/Mix"))
            .expect("id");
        let (owner_row, entry, user_data): (Option<String>, Option<String>, i64) = sql::query_as(
            r#"SELECT
                     (SELECT "OwnerUserId" FROM "FerrofinPlaylists" WHERE "PlaylistId" = ?1),
                     (SELECT "ChildId" FROM "LinkedChildren" WHERE "ParentId" = ?1),
                     (SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1)"#,
        )
        .bind(guid_to_db(new))
        .fetch_one(db.pool())
        .await
        .expect("moved rows");
        assert_eq!(owner_row, Some(guid_to_db(owner)), "the owner row moves");
        assert_eq!(entry, Some(guid_to_db(track)), "the entries move");
        assert_eq!(user_data, 1, "the user data moves");
        assert_eq!(
            at(adopted).await,
            Some(Some("%AppDataPath%/playlists/Kept".to_owned())),
            "a playlist with a path is left alone"
        );

        assert_eq!(
            rekey_pathless_playlists(&db, &mode, &playlists, &paths, None, None)
                .await
                .expect("second boot"),
            0
        );
    }

    /// The repair's playlists folder, id derivation and stored `Path` reader.
    fn playlist_repair_fixture(tmp: &tempfile::TempDir) -> (IdDerivation, String) {
        let root = tmp.path().to_string_lossy().into_owned();
        let mode = IdDerivation::from_meta(Some("jellyfin-10.11.8"), Some(root.clone()));
        (mode, format!("{root}/data/playlists"))
    }

    async fn stored_path(db: &Database, id: Uuid) -> Option<Option<String>> {
        sql::query_scalar(r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_optional(db.pool())
            .await
            .expect("path")
    }

    /// A playlist already at the id a new folder derives (one whose folder
    /// went missing) keeps its id and gets that folder back; the playlist
    /// with no folder takes the next name.
    #[tokio::test]
    async fn a_playlist_with_no_folder_skips_a_name_whose_id_is_taken() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mode, playlists) = playlist_repair_fixture(&tmp);
        let taken_path = format!("{playlists}/Mix");
        let taken = derive_item_id_with(&mode, BaseItemKind::Playlist, &taken_path).expect("id");
        seed_named_item(&db, taken, BaseItemKind::Playlist, "Mix").await;
        set_path(&db, taken, &taken_path).await;
        let pathless = Uuid::new_v4();
        seed_named_item(&db, pathless, BaseItemKind::Playlist, "Mix").await;

        let moved = rekey_pathless_playlists(
            &db,
            &mode,
            &playlists,
            &VirtualPathExpander::identity(),
            None,
            None,
        )
        .await
        .expect("repair");
        assert_eq!(moved, 1);
        assert_eq!(
            stored_path(&db, taken).await,
            Some(Some(taken_path.clone()))
        );
        assert!(Path::new(&taken_path).is_dir(), "its folder is made again");
        let next = format!("{playlists}/Mix1");
        let to = derive_item_id_with(&mode, BaseItemKind::Playlist, &next).expect("id");
        assert_eq!(stored_path(&db, to).await, Some(Some(next)));
        assert_eq!(stored_path(&db, pathless).await, None);
    }

    /// A move that fails is undone: the playlist keeps its id and no folder,
    /// the folder made for it goes, and the next boot runs the repair again.
    #[tokio::test]
    async fn a_failed_playlist_move_is_undone_and_retried_on_the_next_boot() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mode, playlists) = playlist_repair_fixture(&tmp);
        let pathless = Uuid::new_v4();
        seed_named_item(&db, pathless, BaseItemKind::Playlist, "Mix").await;
        sql::query(
            r#"CREATE TRIGGER "fail_rekey" BEFORE UPDATE OF "Id" ON "BaseItems"
               BEGIN SELECT RAISE(ABORT, 'disk full'); END"#,
        )
        .execute(db.writer())
        .await
        .expect("trigger");

        let moved = rekey_pathless_playlists(
            &db,
            &mode,
            &playlists,
            &VirtualPathExpander::identity(),
            None,
            None,
        )
        .await
        .expect("repair");
        assert_eq!(moved, 0);
        assert_eq!(stored_path(&db, pathless).await, Some(None));
        let folder = format!("{playlists}/Mix");
        assert!(!Path::new(&folder).exists(), "the unused folder is removed");

        sql::query(r#"DROP TRIGGER "fail_rekey""#)
            .execute(db.writer())
            .await
            .expect("drop trigger");
        let moved = rekey_pathless_playlists(
            &db,
            &mode,
            &playlists,
            &VirtualPathExpander::identity(),
            None,
            None,
        )
        .await
        .expect("next boot");
        assert_eq!(moved, 1, "the next boot runs it again");
        let to = derive_item_id_with(&mode, BaseItemKind::Playlist, &folder).expect("id");
        assert_eq!(stored_path(&db, to).await, Some(Some(folder)));
    }

    /// A database adopted from `generation` (none: not adopted) with one
    /// library, "Movies", whose location holds `Here.mkv`, and its library
    /// definitions and internal metadata folder in a temporary directory.
    struct SweepFixture {
        db: Database,
        tmp: tempfile::TempDir,
        library: std::sync::Arc<dyn LibraryManager>,
        user: Uuid,
    }

    impl SweepFixture {
        async fn new(generation: Option<&str>) -> Self {
            Self::over(test_db().await, generation).await
        }

        /// [`Self::new`] over `db` (a file-backed database for the snapshot).
        async fn over(db: Database, generation: Option<&str>) -> Self {
            if let Some(generation) = generation {
                db.record_adoption(generation).await.expect("record");
            }
            let user = Uuid::new_v4();
            seed_user(&db, user).await;
            let fixture = Self {
                library: crate::test_support::library_manager_over(db.clone()),
                db,
                tmp: tempfile::tempdir().expect("tmp"),
                user,
            };
            let location = fixture.location("movies");
            std::fs::create_dir_all(&location).expect("location");
            std::fs::write(Path::new(&location).join("Here.mkv"), b"").expect("file");
            fixture.define("Movies", &location);
            fixture
        }

        fn path(&self, relative: &str) -> String {
            self.tmp
                .path()
                .join(relative)
                .to_string_lossy()
                .into_owned()
        }

        fn location(&self, name: &str) -> String {
            self.path(&format!("media/{name}"))
        }

        fn views(&self) -> String {
            self.path("root/default")
        }

        /// A library definition folder `name` with one shortcut to `location`.
        fn define(&self, name: &str, location: &str) {
            let folder = Path::new(&self.views()).join(name);
            std::fs::create_dir_all(&folder).expect("definition");
            std::fs::write(folder.join(format!("{name}.mblink")), location).expect("shortcut");
        }

        /// A movie at `path`, with the fixture user's play state.
        async fn movie(&self, path: &str) -> Uuid {
            let id = Uuid::new_v4();
            seed_item(&self.db, id, BaseItemKind::Movie).await;
            set_path(&self.db, id, path).await;
            seed_user_data(&self.db, self.user, id, true, None).await;
            id
        }

        async fn sweep(&self) -> SweptItems {
            self.sweep_with(&VirtualPathExpander::identity()).await
        }

        async fn sweep_with(&self, paths: &VirtualPathExpander) -> SweptItems {
            let folders =
                crate::virtual_folder_manager::FerrofinVirtualFolderManager::new(self.views());
            sweep_missing_items(
                &self.db,
                self.library.as_ref(),
                &folders,
                paths,
                &self.path("metadata"),
                &self.views(),
            )
            .await
            .expect("sweep")
        }
    }

    /// The play state stored under `item`'s key on `item` and on the placeholder.
    async fn play_state(db: &Database, item: Uuid) -> (i64, i64) {
        let mut counts = [0, 0];
        for (count, on) in counts
            .iter_mut()
            .zip([guid_to_db(item), PLACEHOLDER_ID.to_owned()])
        {
            *count = sql::query_scalar::<i64>(
                r#"SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1 AND "CustomDataKey" = ?2"#,
            )
            .bind(on)
            .bind(item.to_string())
            .fetch_one(db.pool())
            .await
            .expect("count");
        }
        (counts[0], counts[1])
    }

    #[tokio::test]
    async fn a_10_11_adoption_removes_an_item_whose_file_is_gone_and_keeps_its_play_state() {
        let f = SweepFixture::new(Some("10.11.11")).await;
        let movies = f.location("movies");
        let gone = f.movie(&format!("{movies}/Gone (2001)/Gone.mkv")).await;
        let here = f.movie(&format!("{movies}/Here.mkv")).await;
        let poster = f.movie(&f.path("metadata/library/ab/poster.jpg")).await;
        // `StartsWith(…, OrdinalIgnoreCase)`: otherwise it is outside every location.
        let shouted = f.movie(&f.path("METADATA/library/cd/poster.jpg")).await;
        let disc = f.movie(&movies).await;

        assert_eq!(
            f.sweep().await,
            SweptItems {
                deleted_libraries: 0,
                stale: 1
            }
        );
        assert!(!exists(&f.db, gone).await, "its file is gone");
        assert_eq!(
            play_state(&f.db, gone).await,
            (0, 1),
            "kept on the placeholder by its key"
        );
        for kept in [here, poster, shouted, disc] {
            assert!(
                exists(&f.db, kept).await,
                "a file, internal metadata or a folder stays"
            );
        }

        // Once per database.
        let again = f.movie(&format!("{movies}/Also Gone.mkv")).await;
        assert_eq!(f.sweep().await, SweptItems::default());
        assert!(exists(&f.db, again).await);
    }

    #[tokio::test]
    async fn only_a_10_11_adoption_is_swept() {
        for generation in [None, Some("12.0.0"), Some("12.2.0")] {
            let f = SweepFixture::new(generation).await;
            let gone = f.movie(&format!("{}/Gone.mkv", f.location("movies"))).await;
            assert_eq!(f.sweep().await, SweptItems::default(), "{generation:?}");
            assert!(exists(&f.db, gone).await, "{generation:?}");
        }
    }

    #[tokio::test]
    async fn an_unavailable_location_keeps_its_items_and_every_unrooted_one() {
        let f = SweepFixture::new(Some("10.11.8")).await;
        // A library whose location is not mounted, and one whose location is empty.
        f.define("Shows", &f.location("shows"));
        std::fs::create_dir_all(f.location("music")).expect("empty");
        f.define("Music", &f.location("music"));
        let gone = f.movie(&format!("{}/Gone.mkv", f.location("movies"))).await;
        let unmounted = f
            .movie(&format!("{}/Show/S01E01.mkv", f.location("shows")))
            .await;
        let empty = f
            .movie(&format!("{}/Album/01.flac", f.location("music")))
            .await;
        let unrooted = f.movie(&f.path("elsewhere/Old.mkv")).await;

        assert_eq!(
            f.sweep().await,
            SweptItems {
                deleted_libraries: 0,
                stale: 1
            }
        );
        assert!(!exists(&f.db, gone).await, "under a readable location");
        for kept in [unmounted, empty, unrooted] {
            assert!(exists(&f.db, kept).await);
        }
    }

    #[test]
    fn a_listing_whose_first_entry_fails_reads_as_unavailable() {
        assert!(lists_an_entry([Ok::<(), std::io::Error>(())].into_iter()));
        assert!(!lists_an_entry(std::iter::empty::<std::io::Result<()>>()));
        // A share that opens but fails to list (a stale NFS handle).
        assert!(!lists_an_entry(
            [Err::<(), _>(std::io::Error::other("stale handle")), Ok(())].into_iter()
        ));
    }

    /// Owner decision on gl-951: an I/O error is not a missing file. Unlike
    /// upstream, the item stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_item_whose_path_cannot_be_checked_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let f = SweepFixture::new(Some("10.11.8")).await;
        let movies = f.location("movies");
        let locked = Path::new(&movies).join("Locked");
        std::fs::create_dir_all(&locked).expect("locked");
        std::fs::write(locked.join("Film.mkv"), b"").expect("file");
        let film = f.movie(&locked.join("Film.mkv").to_string_lossy()).await;
        let gone = f.movie(&format!("{movies}/Gone.mkv")).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("lock");
        let swept = f.sweep().await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("unlock");

        assert_eq!(
            swept,
            SweptItems {
                deleted_libraries: 0,
                stale: 1
            }
        );
        assert!(exists(&f.db, film).await, "its path could not be checked");
        assert!(!exists(&f.db, gone).await);
    }

    #[tokio::test]
    async fn a_removed_item_keeps_its_file_and_folders_and_virtual_items_are_not_swept() {
        let f = SweepFixture::new(Some("10.11.8")).await;
        let movies = f.location("movies");
        // Outside every location with its file still there: the item goes, the file stays.
        std::fs::create_dir_all(f.path("elsewhere")).expect("elsewhere");
        let old = f.path("elsewhere/Old.mkv");
        std::fs::write(&old, b"media").expect("file");
        let unrooted = f.movie(&old).await;
        let folder = Uuid::new_v4();
        seed_folder_item(&f.db, folder, BaseItemKind::Folder, "Gone Folder", None).await;
        set_path(&f.db, folder, &format!("{movies}/Gone Folder")).await;
        let virtual_item = f.movie(&format!("{movies}/Virtual.mkv")).await;
        sql::query(r#"UPDATE "BaseItems" SET "IsVirtualItem" = 1 WHERE "Id" = ?1"#)
            .bind(guid_to_db(virtual_item))
            .execute(f.db.writer())
            .await
            .expect("virtual");

        assert_eq!(
            f.sweep().await,
            SweptItems {
                deleted_libraries: 0,
                stale: 1
            }
        );
        assert!(!exists(&f.db, unrooted).await);
        assert_eq!(
            std::fs::read(&old).expect("file"),
            b"media",
            "no media file is touched"
        );
        assert!(exists(&f.db, folder).await, "a folder is not swept");
        assert!(
            exists(&f.db, virtual_item).await,
            "a virtual item is not swept"
        );
    }

    #[tokio::test]
    async fn a_removal_snapshots_the_database_first_and_keeps_an_earlier_copy() {
        for earlier in [false, true] {
            let dir = tempfile::tempdir().expect("db dir");
            let f = SweepFixture::over(
                open_file_db(dir.path(), "jellyfin.db").await,
                Some("10.11.8"),
            )
            .await;
            let snapshot = dir.path().join("jellyfin.db.pre-missing-items");
            if earlier {
                std::fs::write(&snapshot, b"an interrupted boot's copy").expect("earlier");
            }
            let gone = f.movie(&format!("{}/Gone.mkv", f.location("movies"))).await;

            assert_eq!(f.sweep().await.stale, 1, "earlier: {earlier}");
            assert!(!exists(&f.db, gone).await);
            if earlier {
                assert_eq!(
                    std::fs::read(&snapshot).expect("snapshot"),
                    b"an interrupted boot's copy",
                    "an existing copy is never overwritten"
                );
            } else {
                // The copy is the database before the removal: the item is in it.
                let copy = ferrofin_db::test_support::open_sqlite_file(&snapshot).await;
                let rows: i64 =
                    sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Id" = ?1"#)
                        .bind(guid_to_db(gone))
                        .fetch_one(&copy)
                        .await
                        .expect("count");
                assert_eq!(rows, 1);
            }
        }
    }

    #[tokio::test]
    async fn an_item_under_the_metadata_directory_is_kept_through_its_token() {
        let f = SweepFixture::new(Some("10.11.8")).await;
        let poster = f.movie("%MetadataPath%/library/ab/poster.jpg").await;
        let paths = std::sync::Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
            f.path("data"),
            "log",
            "config",
            "cache",
            "web",
        ));
        paths.set_internal_metadata_path(Some(&f.path("metadata")));
        // Unexpanded, the stored path would read as outside every location.
        assert_eq!(
            f.sweep_with(&VirtualPathExpander::from_paths(paths)).await,
            SweptItems::default()
        );
        assert!(exists(&f.db, poster).await);
    }

    #[tokio::test]
    async fn an_unrooted_item_goes_unless_its_library_definition_is_gone() {
        let f = SweepFixture::new(Some("10.11.8")).await;
        let unrooted = f.movie(&f.path("elsewhere/Old.mkv")).await;
        // A library the database knows whose definition folder is gone: its
        // location resolves nowhere, so its items read as unrooted.
        let gone_library = Uuid::new_v4();
        seed_folder_item(
            &f.db,
            gone_library,
            BaseItemKind::CollectionFolder,
            "Gone",
            None,
        )
        .await;
        set_path(&f.db, gone_library, &format!("{}/Gone", f.views())).await;
        let in_gone_library = f.movie(&f.path("old-media/Kept.mkv")).await;
        sql::query(r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?1, ?2)"#)
            .bind(guid_to_db(in_gone_library))
            .bind(guid_to_db(gone_library))
            .execute(f.db.writer())
            .await
            .expect("ancestor");

        assert_eq!(
            f.sweep().await,
            SweptItems {
                deleted_libraries: 0,
                stale: 1
            }
        );
        assert!(!exists(&f.db, unrooted).await, "every location is readable");
        assert_eq!(play_state(&f.db, unrooted).await, (0, 1));
        assert!(
            exists(&f.db, in_gone_library).await,
            "its library definition is what went"
        );
    }

    #[tokio::test]
    async fn an_item_whose_top_parent_is_gone_is_removed_with_its_children() {
        let f = SweepFixture::new(Some("10.11.8")).await;
        let folder = Uuid::new_v4();
        seed_folder_item(&f.db, folder, BaseItemKind::Folder, "Movies", None).await;
        let (orphan, kept) = (Uuid::new_v4(), Uuid::new_v4());
        crate::test_support::seed_top_parented_item(
            &f.db,
            orphan,
            BaseItemKind::Series,
            "Old",
            Uuid::new_v4(),
        )
        .await;
        crate::test_support::seed_top_parented_item(
            &f.db,
            kept,
            BaseItemKind::Series,
            "Kept",
            folder,
        )
        .await;
        let season = Uuid::new_v4();
        seed_folder_item(
            &f.db,
            season,
            BaseItemKind::Season,
            "Season 1",
            Some(orphan),
        )
        .await;
        // A view the library manager never deletes: logged and skipped.
        let view = Uuid::new_v4();
        crate::test_support::seed_top_parented_item(
            &f.db,
            view,
            BaseItemKind::UserView,
            "Old",
            Uuid::new_v4(),
        )
        .await;
        // An item of a library on disk whose `CollectionFolder` row is missing
        // (an install an earlier Ferrofin adopted): the listing restores the
        // row, so its items are not of a deleted library.
        let folders = crate::virtual_folder_manager::FerrofinVirtualFolderManager::new(f.views());
        let movies = folders.get_virtual_folders().await.expect("folders")[0]
            .item_id
            .clone()
            .expect("library id");
        let in_live_library = Uuid::new_v4();
        crate::test_support::seed_top_parented_item(
            &f.db,
            in_live_library,
            BaseItemKind::Series,
            "Live",
            Uuid::parse_str(&movies).expect("id"),
        )
        .await;

        assert_eq!(
            f.sweep().await,
            SweptItems {
                deleted_libraries: 1,
                stale: 0
            }
        );
        assert!(!exists(&f.db, orphan).await);
        assert!(!exists(&f.db, season).await, "its children go with it");
        for kept in [kept, view, in_live_library] {
            assert!(exists(&f.db, kept).await);
        }
        assert_eq!(
            f.sweep().await,
            SweptItems::default(),
            "done, the refused delete included"
        );
    }

    #[tokio::test]
    async fn no_library_location_keeps_every_item() {
        let f = SweepFixture::new(Some("10.11.8")).await;
        std::fs::remove_dir_all(Path::new(&f.views()).join("Movies")).expect("undefine");
        let gone = f.movie(&format!("{}/Gone.mkv", f.location("movies"))).await;
        let unrooted = f.movie(&f.path("elsewhere/Old.mkv")).await;

        assert_eq!(f.sweep().await, SweptItems::default());
        assert!(
            exists(&f.db, gone).await,
            "outside every location, and none resolved"
        );
        assert!(exists(&f.db, unrooted).await);
    }

    /// The four roots `CleanupOrphanedExternalData` sweeps, under `dir`.
    fn extracted_roots(dir: &Path) -> ExtractedDataRoots {
        ExtractedDataRoots {
            data: dir.join("data"),
            trickplay: dir.join("data/trickplay"),
            internal_metadata: dir.join("metadata"),
        }
    }

    /// An item's folder under a GUID-indexed root, `{root}/{xx}/{name}`,
    /// with a file in it.
    fn id_folder(root: &Path, name: &str) -> PathBuf {
        let folder = root.join(&name[..2]).join(name);
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("data"), b"x").expect("file");
        folder
    }

    /// An orphan's attachment, subtitle and trickplay folders go whole and
    /// its chapter images go from its metadata folder, which stays; a stored
    /// item keeps all of them in either id spelling; folders that are not
    /// `{xx}/{id}` stay; a second boot is a no-op.
    #[tokio::test]
    async fn orphaned_extracted_data_is_removed_once() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("temp");
        let roots = extracted_roots(dir.path());
        let (live, orphan) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, live, BaseItemKind::Movie).await;
        let spellings = |id: Uuid| {
            [
                id.hyphenated().to_string(),
                id.simple().to_string().to_uppercase(),
            ]
        };
        let mut kept = Vec::new();
        let mut gone = Vec::new();
        for root in [
            roots.data.join("attachments"),
            roots.data.join("subtitles"),
            roots.trickplay.clone(),
        ] {
            for name in spellings(live) {
                kept.push(id_folder(&root, &name));
            }
            for name in spellings(orphan) {
                gone.push(id_folder(&root, &name));
            }
            // Not two characters, not an id, a `urn:uuid:` name: no item's.
            let odd = root.join("abc").join(orphan.hyphenated().to_string());
            std::fs::create_dir_all(&odd).expect("odd");
            kept.push(odd);
            kept.push(id_folder(&root, "zz-not-an-id"));
            kept.push(id_folder(&root, &orphan.urn().to_string()));
        }
        // The metadata root: only an orphan's `chapters` folder goes.
        let metadata = roots.internal_metadata.join("library");
        let orphan_meta = id_folder(&metadata, &orphan.simple().to_string());
        std::fs::create_dir_all(orphan_meta.join("chapters")).expect("chapters");
        let live_meta = id_folder(&metadata, &live.simple().to_string());
        std::fs::create_dir_all(live_meta.join("chapters")).expect("chapters");
        // The `{ID}` art folder earlier builds wrote is no `{xx}/{id}` folder.
        let art = metadata.join(orphan.hyphenated().to_string().to_uppercase());
        std::fs::create_dir_all(&art).expect("art");

        let removed = cleanup_orphaned_external_data(&db, &roots)
            .await
            .expect("sweep");
        assert_eq!(
            removed,
            gone.len() + 1,
            "every orphan folder and the chapters"
        );
        for folder in &gone {
            assert!(!folder.exists(), "{} removed", folder.display());
        }
        for folder in &kept {
            assert!(folder.exists(), "{} kept", folder.display());
        }
        assert!(
            !orphan_meta.join("chapters").exists(),
            "orphan's chapters removed"
        );
        assert!(
            orphan_meta.join("data").exists(),
            "the rest of its metadata folder stays"
        );
        assert!(
            live_meta.join("chapters").exists(),
            "a stored item's chapters stay"
        );
        assert!(art.exists(), "an art folder is not swept");

        let late = id_folder(&roots.trickplay, &Uuid::new_v4().hyphenated().to_string());
        assert_eq!(
            cleanup_orphaned_external_data(&db, &roots)
                .await
                .expect("again"),
            0
        );
        assert!(late.exists(), "a second boot sweeps nothing");
    }

    /// No root on disk: nothing to do, and the sweep is still done.
    #[tokio::test]
    async fn missing_roots_are_skipped_and_the_sweep_is_done() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("temp");
        let roots = extracted_roots(dir.path());
        assert_eq!(
            cleanup_orphaned_external_data(&db, &roots)
                .await
                .expect("sweep"),
            0
        );
        let orphan = id_folder(&roots.trickplay, &Uuid::new_v4().hyphenated().to_string());
        cleanup_orphaned_external_data(&db, &roots)
            .await
            .expect("again");
        assert!(orphan.exists(), "done on the first boot");
    }

    /// A root or a prefix folder that cannot be listed is passed over and the
    /// sweep runs again on the next boot.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case::root(false)]
    #[case::prefix_folder(true)]
    #[tokio::test]
    async fn an_unlistable_folder_is_swept_on_the_next_boot(#[case] prefix: bool) {
        use std::os::unix::fs::PermissionsExt as _;
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("temp");
        let roots = extracted_roots(dir.path());
        let orphan = id_folder(&roots.trickplay, &Uuid::new_v4().hyphenated().to_string());
        let locked = if prefix {
            orphan.parent().expect("prefix").to_path_buf()
        } else {
            roots.trickplay.clone()
        };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("lock");
        let listable = std::fs::read_dir(&locked).is_ok();
        let first = cleanup_orphaned_external_data(&db, &roots).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("unlock");
        if listable {
            // Running as root: permissions do not stop the listing, and
            // nothing here can be checked.
            eprintln!("skipped: the locked folder is still listable (running as root?)");
            return;
        }
        assert_eq!(first.expect("sweep"), 0);
        assert!(orphan.exists());
        assert_eq!(
            cleanup_orphaned_external_data(&db, &roots)
                .await
                .expect("again"),
            1,
            "swept on the next boot"
        );
        assert!(!orphan.exists());
    }

    /// An item stored after the ids were first read (the previous version
    /// still scanning) keeps its folder: the ids are read again before
    /// anything goes.
    #[tokio::test]
    async fn an_item_stored_during_the_walk_keeps_its_folder() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("temp");
        let roots = extracted_roots(dir.path());
        let (stored, orphan) = (Uuid::new_v4(), Uuid::new_v4());
        let stored_folder = id_folder(&roots.trickplay, &stored.hyphenated().to_string());
        let orphan_folder = id_folder(&roots.trickplay, &orphan.hyphenated().to_string());
        // The ids as the boot first read them, before `stored` was saved.
        let before = std::sync::Arc::new(HashSet::new());
        seed_item(&db, stored, BaseItemKind::Movie).await;
        let removed = sweep_orphaned_root(&db, "trickplay", roots.trickplay.clone(), None, &before)
            .await
            .expect("sweep");
        assert_eq!((removed.removed, removed.complete), (1, true));
        assert!(stored_folder.exists(), "stored since: kept");
        assert!(!orphan_folder.exists());
    }

    /// `Guid.TryParse`'s spellings that the server writes; nothing else.
    #[test]
    fn folder_names_parse_as_ids_in_the_spellings_both_parsers_take() {
        let id = Uuid::new_v4();
        for name in [
            id.simple().to_string(),
            id.simple().to_string().to_uppercase(),
            id.hyphenated().to_string(),
            id.hyphenated().to_string().to_uppercase(),
            id.braced().to_string(),
        ] {
            assert_eq!(folder_guid(&name), Some(id), "{name}");
        }
        for name in [
            id.urn().to_string(),
            format!("({})", id.hyphenated()),
            format!(" {}", id.hyphenated()),
            "ab".to_owned(),
            String::new(),
        ] {
            assert_eq!(folder_guid(&name), None, "{name}");
        }
    }
}

// Rebases the paths a database stores under a previous program-data directory
// onto this server's directories (gl-1165), relative ones included (gl-1668).
//
// Jellyfin stores `{program data}/root`, its library folders and every image
// path absolute: `ReverseVirtualPath` tokenises only `{program data}/data` and
// the metadata directory, and `BaseItemMapper.MapImageToEntity` saves image
// paths raw. Ferrofin tokenises the same two directories on every save
// (gl-1581), and never rewrites those rows; only a row an earlier build stored
// resolved is rebased here. The ids of items under
// program data are derived from the path relative to it (`GetNewItemId`), so
// after the directory moves (a Debian `/var/lib/jellyfin` adopted into
// `/var/lib/ferrofin`, or Ferrofin's own data directory relocated) every id
// still matches and only the stored paths are stale.
//
// Upstream resets only the root folders' own paths after a move
// (`CreateRootFolder`, `GetUserRootFolder`); everything else stays where it
// was, in Jellyfin too. The repair is Ferrofin's own because its documented
// migration is such a move. It stores what upstream would have stored had it
// written under the new directories, and writes nothing on a server that did
// not move.

/// The columns that can hold a program-data path.
const PATH_COLUMNS: [(&str, &str); 7] = [
    ("BaseItems", "Path"),
    ("BaseItemImageInfos", "Path"),
    ("Chapters", "ImagePath"),
    ("MediaStreamInfos", "Path"),
    ("ImageInfos", "Path"),
    ("FerrofinLiveTvRecordings", "Path"),
    ("FerrofinLiveTvListingProviders", "Path"),
];

/// The table holding user profile images, which are also found by their
/// `users/<name>` folder ([`profile_image_target`]).
const PROFILE_IMAGE_TABLE: &str = "ImageInfos";

/// The extension of the database snapshot [`rebase_program_data_paths`]
/// takes (`jellyfin.db.pre-program-data-move`).
const PROGRAM_DATA_SNAPSHOT_EXTENSION: &str = "db.pre-program-data-move";

/// This server's directories, as absolute paths.
#[derive(Debug, Clone)]
pub struct ProgramDataDirs {
    /// `{program data}/root`, the aggregate root folder.
    pub root: String,
    /// The internal metadata directory.
    pub metadata: String,
    /// `{program data}/data`.
    pub data: String,
    /// The configuration directory.
    pub config: String,
}

impl ProgramDataDirs {
    /// Each directory with the name it has under program data, which is where
    /// a previous program-data directory kept it.
    fn by_name(&self) -> [(&'static str, &str); 4] {
        [
            ("root", &self.root),
            ("metadata", &self.metadata),
            ("data", &self.data),
            ("config", &self.config),
        ]
    }
}

/// What [`rebase_program_data_paths`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebased {
    /// The previous program-data directories the database's rows named.
    pub from: Vec<String>,
    /// Rows rewritten across every path column.
    pub rows: u64,
}

/// Rewrites the paths a database stores under a previous program-data
/// directory onto `dirs`.
///
/// The previous directories come from rows whose ids survive a move and whose
/// paths have a fixed place under program data
/// (`previous_program_data_dirs`). Each path in `PATH_COLUMNS` under one of
/// them is rewritten once, from its stored value, to the same place under the
/// matching directory of `dirs` (`{old}/root`, `{old}/metadata`, `{old}/data`,
/// `{old}/config`), and a profile image `…/users/<name>/<file>` to
/// `{config}/users/<name>/<file>`, but only when that file exists: a file that
/// did not move keeps its row. A path that already works under one of `dirs`
/// is left alone, which settles a move into or out of a subdirectory of the
/// old directory. The rewrite takes a database snapshot first (not on
/// PostgreSQL, which has no file to copy) and commits whole.
///
/// Returns `None` when nothing was rewritten. A server that did not move only
/// reads its root and library rows. A library row whose own folder was not
/// copied keeps naming the old directory, so each start checks again until it
/// is; the two root rows are re-pathed after this pass on the start that finds
/// them moved (`AggregateFolderStore::ensure`, `UserRootFolderStore::ensure`).
///
/// # Errors
/// Returns [`ServiceError`] if a query or the snapshot fails; no row is
/// changed in that case.
pub async fn rebase_program_data_paths(
    db: &Database,
    derivation: &IdDerivation,
    dirs: &ProgramDataDirs,
) -> Result<Option<Rebased>, ServiceError> {
    let Some(plan) = plan_rebase(db, derivation, dirs).await? else {
        return Ok(None);
    };
    apply_rebase(db, &plan).await
}

/// The rewrites [`rebase_program_data_paths`] makes, read without the write
/// lock: [`apply_rebase`] writes each only if its row still holds the path
/// read here.
#[derive(Debug, Clone)]
struct RebasePlan {
    /// The previous program-data directories.
    from: Vec<String>,
    /// `(index into PATH_COLUMNS, rowid, stored path, new path)`; on PostgreSQL a
    /// running number takes the place of the rowid ([`rows_to_check`]).
    rewrites: Vec<(usize, i64, String, String)>,
}

/// The previous directories and each row's rewrite, or `None` when nothing
/// moved or no moved file is there.
async fn plan_rebase(
    db: &Database,
    derivation: &IdDerivation,
    dirs: &ProgramDataDirs,
) -> Result<Option<RebasePlan>, ServiceError> {
    let previous = previous_program_data_dirs(db, derivation, dirs).await?;
    if previous.is_empty() {
        return Ok(None);
    }
    // Keyed by column and rowid: a row under two nested previous directories
    // is found twice and rewritten once.
    let mut stored = BTreeMap::new();
    for (column, (table, name)) in PATH_COLUMNS.into_iter().enumerate() {
        for (rowid, path) in rows_to_check(db, table, name, &previous).await? {
            stored.insert((column, rowid), path);
        }
    }
    // One line before the file checks, which on slow storage can take a while.
    tracing::info!(
        paths = stored.len(),
        from = ?previous,
        "checking stored paths under a previous program-data directory"
    );
    let (checked_dirs, checked_previous) = (dirs.clone(), previous.clone());
    // `try_exists` per row: the blocking pool, not a runtime worker.
    let rewrites: Vec<(usize, i64, String, String)> = tokio::task::spawn_blocking(move || {
        stored
            .into_iter()
            .filter_map(|((column, rowid), path)| {
                let profile = PATH_COLUMNS[column].0 == PROFILE_IMAGE_TABLE;
                rebased_path(&path, &checked_previous, &checked_dirs, profile)
                    .map(|to| (column, rowid, path, to))
            })
            .collect()
    })
    .await
    .map_err(|err| ServiceError::Backend(format!("checking moved paths: {err}")))?;
    Ok((!rewrites.is_empty()).then_some(RebasePlan {
        from: previous,
        rewrites,
    }))
}

/// Writes `plan` in one transaction, on SQLite after a snapshot of the file; a
/// row saved since the plan was read keeps its value. `None` when no row was rewritten.
async fn apply_rebase(db: &Database, plan: &RebasePlan) -> Result<Option<Rebased>, ServiceError> {
    let rows = match db.backend() {
        Backend::Sqlite => {
            // It rewrites paths users' artwork hangs on: the file as it was goes
            // aside first, as before the other row-rewriting repairs.
            if let Some(backup) = db.snapshot_once(PROGRAM_DATA_SNAPSHOT_EXTENSION).await? {
                tracing::info!(
                    backup = %backup.display(),
                    "database snapshot taken before rewriting paths under a previous program-data \
                     directory"
                );
            }
            rewrite_paths(db, &PATH_COLUMNS, &plan.rewrites).await?
        }
        Backend::Postgres => rewrite_paths_by_value(db, &plan.rewrites).await?,
    };
    Ok((rows > 0).then(|| Rebased {
        from: plan.from.clone(),
        rows,
    }))
}

/// Writes `rewrites`, `(index into columns, rowid, stored path, new path)`,
/// in one transaction, each only where its row still holds the stored path:
/// a row saved since it was read keeps its value. Returns the rows written.
async fn rewrite_paths(
    db: &Database,
    columns: &[(&str, &str)],
    rewrites: &[(usize, i64, String, String)],
) -> Result<u64, ServiceError> {
    // One statement per column, not per row, keeps the write lock short (the
    // other version waits for it only through its busy timeout): each column's
    // rewrites go into a temporary table keyed by rowid, and the column is
    // updated from it.
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    sql::query(
        r#"CREATE TEMP TABLE "FerrofinPathRebase"
           ("Row" INTEGER PRIMARY KEY, "Old" TEXT NOT NULL, "New" TEXT NOT NULL)"#,
    )
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    let mut rows = 0;
    for (column, &(table, name)) in columns.iter().enumerate() {
        let moves: Vec<(i64, &str, &str)> = rewrites
            .iter()
            .filter(|(of, ..)| *of == column)
            .map(|(_, rowid, from, to)| (*rowid, from.as_str(), to.as_str()))
            .collect();
        if moves.is_empty() {
            continue;
        }
        let moves =
            serde_json::to_string(&moves).map_err(|e| ServiceError::Backend(e.to_string()))?;
        sql::query(r#"DELETE FROM temp."FerrofinPathRebase""#)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sql::query(
            r#"INSERT INTO temp."FerrofinPathRebase" ("Row", "Old", "New")
               SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'),
                      json_extract(value, '$[2]')
               FROM json_each(?1)"#,
        )
        .bind(moves)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // Table and column names come from the callers' constants.
        // Compare-and-set: a row saved since it was read keeps its value.
        rows += sql::query(sql::AssertSqlSafe(format!(
            r#"UPDATE "{table}" SET "{name}" = r."New" FROM temp."FerrofinPathRebase" r
               WHERE r."Row" = "{table}".rowid AND r."Old" = "{table}"."{name}""#
        )))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
    }
    sql::query(r#"DROP TABLE temp."FerrofinPathRebase""#)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(rows)
}

/// [`rewrite_paths`] of [`PATH_COLUMNS`] on PostgreSQL, which has no rowid: each
/// row that holds a stored path gets its new one.
async fn rewrite_paths_by_value(
    db: &Database,
    rewrites: &[(usize, i64, String, String)],
) -> Result<u64, ServiceError> {
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let mut rows = 0;
    for (column, (table, name)) in PATH_COLUMNS.into_iter().enumerate() {
        let moves: Vec<(&str, &str)> = rewrites
            .iter()
            .filter(|(of, ..)| *of == column)
            .map(|(_, _, from, to)| (from.as_str(), to.as_str()))
            .collect();
        if moves.is_empty() {
            continue;
        }
        let moves =
            serde_json::to_string(&moves).map_err(|e| ServiceError::Backend(e.to_string()))?;
        // Table and column names come from `PATH_COLUMNS`.
        rows += sql::query(sql::AssertSqlSafe(format!(
            r#"UPDATE "{table}" SET "{name}" = json_extract(r.value, '$[1]')
               FROM json_each(?1) r WHERE "{table}"."{name}" = json_extract(r.value, '$[0]')"#
        )))
        .bind(moves)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
    }
    tx.commit().await.map_err(db_err)?;
    Ok(rows)
}

/// The previous program-data directories the database's rows still name.
///
/// Each is read from a row whose id survives a move, by the place that row's
/// path has under program data: the aggregate root (`root`), the user root
/// (`root/default`) and each library folder whose id is the one its name
/// derives under this server's root (`root/default/<name>`). The aggregate
/// root's `ensure()` re-paths it on the first start after a move (since
/// v1.4.0), and the user root's `ensure()` re-paths that one, so on a database
/// started since, the libraries are what still name the old directory. Both
/// run after this pass, which reads them first. A relative directory counts:
/// a server started with a relative data directory before every directory was
/// made absolute (gl-1151) stored its paths relative, and they move like any
/// others: onto this server's directories, where the file exists. Empty when
/// no row names a directory other than this server's program data, and for a
/// database with [`IdDerivation::LegacyLowercase`] ids: they embed the path as
/// it was stored, so after a move none is the id derived here.
async fn previous_program_data_dirs(
    db: &Database,
    derivation: &IdDerivation,
    dirs: &ProgramDataDirs,
) -> Result<Vec<String>, ServiceError> {
    let root = Path::new(&dirs.root);
    let Some(program_data) = root.parent() else {
        return Ok(Vec::new());
    };
    let user_views = root.join("default");
    let aggregate = crate::item_type_lookup::aggregate_folder_id(derivation, &dirs.root);
    let user_root =
        crate::item_type_lookup::user_root_folder_id(derivation, &user_views.to_string_lossy());
    let rows: Vec<(String, String)> = sql::query_as(
        r#"SELECT "Id", "Path" FROM "BaseItems"
           WHERE ("Id" IN (?1, ?2) OR "Type" = ?3) AND "Path" IS NOT NULL"#,
    )
    .bind(aggregate.map(guid_to_db))
    .bind(user_root.map(guid_to_db))
    .bind(stored_type_name(BaseItemKind::CollectionFolder))
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    let mut previous = BTreeSet::new();
    for (id, path) in rows {
        let (Ok(id), path) = (Uuid::parse_str(&id), Path::new(&path)) else {
            continue;
        };
        let place = if Some(id) == aggregate {
            PathBuf::from("root")
        } else if Some(id) == user_root {
            PathBuf::from("root/default")
        } else {
            let Some(name) = path.file_name() else {
                continue;
            };
            let at_this_root = user_views.join(name);
            if derive_item_id_with(
                derivation,
                BaseItemKind::CollectionFolder,
                &at_this_root.to_string_lossy(),
            ) != Some(id)
            {
                continue;
            }
            Path::new("root/default").join(name)
        };
        // A relative directory is one a server started with a relative data
        // directory stored (gl-1668); an empty one would name every path.
        if let Some(old) = path
            .ends_with(&place)
            .then(|| path.ancestors().nth(place.components().count()))
            .flatten()
            .filter(|old| !old.as_os_str().is_empty() && *old != program_data)
        {
            previous.insert(old.to_string_lossy().into_owned());
        }
    }
    Ok(previous.into_iter().collect())
}

/// The `(rowid, path)` rows of `table.column` that may move: those under a
/// `previous` directory, and every profile image (its old configuration
/// directory need not have been under program data, as Debian's
/// `/etc/jellyfin` is not). On PostgreSQL, which has no rowid, each path once,
/// with a number of its own.
async fn rows_to_check(
    db: &Database,
    table: &str,
    column: &str,
    previous: &[String],
) -> Result<Vec<(i64, String)>, ServiceError> {
    let rowid = match db.backend() {
        Backend::Sqlite => "rowid",
        Backend::Postgres => "CAST(0 AS BIGINT)",
    };
    // Table and column names come from `PATH_COLUMNS`; the directory is bound.
    let mut found: Vec<(i64, String)> = Vec::new();
    let previous = if table == PROFILE_IMAGE_TABLE {
        found = sql::query_as(sql::AssertSqlSafe(format!(
            r#"SELECT {rowid}, "{column}" FROM "{table}" WHERE "{column}" IS NOT NULL"#
        )))
        .fetch_all(db.pool())
        .await
        .map_err(db_err)?;
        &[]
    } else {
        previous
    };
    for old in previous {
        // Paths below the directory (never the directory itself, which names
        // none of its subdirectories): `/var/lib/jellyfin/`, or `/` for the root.
        let below = format!("{}/", old.trim_end_matches('/'));
        let rows: Vec<(i64, String)> = sql::query_as(sql::AssertSqlSafe(format!(
            r#"SELECT {rowid}, "{column}" FROM "{table}"
               WHERE substr("{column}", 1, length(?1)) = ?1"#
        )))
        .bind(below)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)?;
        found.extend(rows);
    }
    if db.backend() == Backend::Postgres {
        let paths: BTreeSet<String> = found.into_iter().map(|(_, path)| path).collect();
        return Ok((0..).zip(paths).collect());
    }
    Ok(found)
}

/// Where `stored` moves to: see [`rebase_program_data_paths`].
///
/// Of the previous directories, the longest that holds `stored` is tried first
/// (`TryReplaceSubPath`, so a directory matches only whole components), and
/// the first target whose file exists wins; a profile image falls back to
/// [`profile_image_target`]. `None` keeps the row as it is.
fn rebased_path(
    stored: &str,
    previous: &[String],
    dirs: &ProgramDataDirs,
    profile: bool,
) -> Option<String> {
    let exists = |path: &str| Path::new(path).try_exists().is_ok_and(|found| found);
    let current = dirs.by_name();
    if current
        .iter()
        .any(|(_, dir)| Path::new(stored).starts_with(dir))
        && exists(stored)
    {
        return None;
    }
    let mut targets = Vec::new();
    for old in previous {
        for (name, to) in current {
            let from = Path::new(old).join(name).to_string_lossy().into_owned();
            if let Some(target) =
                ferrofin_util::path_extensions::try_replace_sub_path(stored, &from, to)
            {
                targets.push((from.len(), target));
            }
        }
    }
    targets.sort_by_key(|(prefix, _)| std::cmp::Reverse(*prefix));
    let profile_target = profile.then(|| profile_image_target(stored, &dirs.config));
    targets
        .into_iter()
        .map(|(_, target)| target)
        .chain(profile_target.flatten())
        .find(|target| target != stored && exists(target))
}

/// `{config}/users/<name>/<file>` for a profile image stored as
/// `…/users/<name>/<file>`, where upstream saves one
/// (`{UserConfigurationDirectoryPath}/{Username}`, `ImageController`). The
/// folder keeps the name the image was saved under, which a rename does not
/// change, so that is the name used.
fn profile_image_target(stored: &str, config: &str) -> Option<String> {
    let path = Path::new(stored);
    let file = path.file_name()?;
    let user = path.parent()?;
    let name = user.file_name()?;
    if user.parent()?.file_name()? != "users" {
        return None;
    }
    Some(
        Path::new(config)
            .join("users")
            .join(name)
            .join(file)
            .to_string_lossy()
            .into_owned(),
    )
}

// Stores the paths an earlier Ferrofin wrote resolved under this server's own
// data and metadata directories the way every save does since gl-1581
// (gl-1616).
//
// A save stores `BaseItems.Path` and `MediaStreamInfos.Path` through
// `VirtualPathExpander::reverse`, but the scan writes a row only when it
// changed, comparing it expanded, so a row an earlier build stored resolved
// keeps that form until something else about it changes, and a by-name item,
// a user view, the playlists folder or an external stream rarely does. Those
// rows name this server's directories, which an export into another layout or
// a move of the metadata directory leaves behind.

/// The columns upstream stores through `ReverseVirtualPath`: `BaseItems.Path`
/// (`BaseItemMapper.Map` → `GetPathToSave`, `BaseItemMapper.cs:272,531-538`)
/// and `MediaStreamInfos.Path` (`MediaStreamRepository.cs:69-87,209`). Image
/// and chapter paths are stored raw upstream (`MapImageToEntity`), and so are
/// they here.
const VIRTUAL_PATH_COLUMNS: [(&str, &str); 2] =
    [("BaseItems", "Path"), ("MediaStreamInfos", "Path")];

/// Rewrites each path in `BaseItems.Path` and `MediaStreamInfos.Path` stored
/// at or under this server's data or internal metadata directory into the
/// form a save stores ([`VirtualPathExpander::reverse`]: `%AppDataPath%/…`,
/// `%MetadataPath%/…`): by-name items, user views, the playlists folder and
/// playlists, items under the data directory (recordings in the default
/// `livetv/recordings`), and external stream files there. Library folders
/// (under `{program data}/root`), media outside the two directories and
/// paths already tokenised are not touched.
///
/// A path is rewritten only when expanding its new form gives back the
/// stored text exactly, so no row changes what it names and every read
/// returns what it returned before; that is also why no snapshot is taken,
/// which would cost a full database's disk on nearly every install. A path
/// that names a directory in another spelling (case) is left as it is. The
/// rows are read per directory in partitions (`virtual_path_candidates_sql`),
/// each written in its own short transaction, compare-and-set: a row the
/// previous version saves meanwhile keeps its value, and one it saves after
/// this ran stays resolved, which every reader expands alike. Runs once per
/// database (`FerrofinMeta`); an interrupted pass runs again from the start
/// on the next boot.
///
/// Returns the rows rewritten.
///
/// # Errors
/// Returns [`ServiceError`] if a read or a partition's write fails; the
/// partitions written before stay, and the next boot runs it again.
pub async fn reverse_stored_virtual_paths(
    db: &Database,
    paths: &VirtualPathExpander,
) -> Result<u64, ServiceError> {
    reverse_virtual_paths_in_partitions(db, paths, REPAIR_PARTITION).await
}

/// The next partition of `table`'s `(rowid, column)` rows whose path lies in
/// `[?1, ?3)` after the `(path, rowid)` cursor `(?1, ?2)`, at most `?4`, in
/// `(path, rowid)` order. For `BaseItems` that is a range seek on
/// `IX_BaseItems_Path` in index order (`EXPLAIN QUERY PLAN` pinned by
/// `the_base_items_read_seeks_the_path_index`); `MediaStreamInfos` has no
/// path index, so each of its partitions is a scan, and the external stream
/// files under these directories are few.
fn virtual_path_candidates_sql(table: &str, column: &str) -> String {
    // Table and column names come from `VIRTUAL_PATH_COLUMNS`.
    format!(
        r#"SELECT rowid, "{column}" FROM "{table}"
           WHERE "{column}" >= ?1 AND ("{column}", rowid) > (?1, ?2) AND "{column}" < ?3
           ORDER BY "{column}", rowid LIMIT ?4"#
    )
}

/// [`reverse_stored_virtual_paths`], reading `partition` rows at a time.
async fn reverse_virtual_paths_in_partitions(
    db: &Database,
    paths: &VirtualPathExpander,
    partition: i64,
) -> Result<u64, ServiceError> {
    const KEY: &str = "virtual_paths_reversed_v160";
    let (Some(data), Some(metadata)) = (paths.data_path(), paths.internal_metadata_path()) else {
        return Ok(0);
    };
    if !once_on_sqlite(db, KEY).await? {
        return Ok(0);
    }
    tracing::info!(
        "storing the item and stream paths under the data and metadata directories \
         as %AppDataPath% and %MetadataPath%"
    );
    let mut rewritten = 0;
    for (column, (table, name)) in VIRTUAL_PATH_COLUMNS.into_iter().enumerate() {
        let sql = virtual_path_candidates_sql(table, name);
        for dir in [&data, &metadata] {
            // Every path that starts with the directory, as stored, byte for
            // byte: `]` sorts after both `/` and `\`, so a Windows directory's
            // rows are in range too (`path_prefix_range` covers `/` only), and
            // `reverse` turns down a look-alike sibling (`data-old`).
            let dir = dir.trim_end_matches(['/', '\\']);
            let end = format!("{dir}]");
            let mut cursor = (dir.to_owned(), i64::MIN);
            loop {
                let rows: Vec<(i64, String)> = sql::query_as(sql::AssertSqlSafe(sql.as_str()))
                    .bind(&cursor.0)
                    .bind(cursor.1)
                    .bind(&end)
                    .bind(partition)
                    .fetch_all(db.pool())
                    .await
                    .map_err(db_err)?;
                let more = i64::try_from(rows.len()).is_ok_and(|read| read >= partition);
                let Some((last, last_path)) = rows.last() else {
                    break;
                };
                cursor = (last_path.clone(), *last);
                let rewrites: Vec<(usize, i64, String, String)> = rows
                    .into_iter()
                    .filter_map(|(rowid, stored)| {
                        let reversed = paths.reverse(&stored);
                        (reversed != stored && paths.expand(&reversed) == stored)
                            .then_some((column, rowid, stored, reversed))
                    })
                    .collect();
                if !rewrites.is_empty() {
                    rewritten += rewrite_paths(db, &VIRTUAL_PATH_COLUMNS, &rewrites).await?;
                }
                if !more {
                    break;
                }
            }
        }
    }
    done(db, KEY).await?;
    Ok(rewritten)
}

/// [`reverse_stored_virtual_paths`] and its log line, for the composition
/// root. A failure is a warning and never stops the boot: every reader
/// expands both forms, and the next boot runs it again. Returns whether it
/// succeeded.
pub async fn run_reverse_stored_virtual_paths(db: &Database, paths: &VirtualPathExpander) -> bool {
    let result = reverse_stored_virtual_paths(db, paths).await;
    match &result {
        Ok(0) => {}
        Ok(rows) => tracing::info!(
            rows,
            "stored the item and stream paths under the data and metadata directories \
             as %AppDataPath% and %MetadataPath%"
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not store the item and stream paths under the data and metadata \
             directories as %AppDataPath% and %MetadataPath%; the next boot runs it again"
        ),
    }
    result.is_ok()
}

// Stores `HasSubtitles` in the `Data` of the videos an earlier Ferrofin probed
// (gl-1911). Since gl-1632 a probe stores it there, as `FFProbeVideoInfo`
// does (`video.HasSubtitles = mediaStreams.Any(subtitle)`, the only place
// Jellyfin keeps it), but a video is probed again only when its file changes,
// and Jellyfin 12.4 does not re-probe an unchanged file either, so a database
// returned to Jellyfin read every such video as having none.

/// The `FerrofinMeta` key of [`store_has_subtitles`].
const HAS_SUBTITLES_STORED: &str = "has_subtitles_stored_v160";

/// Sets `HasSubtitles` in the `Data` of every video row (`Video` and its
/// subclasses) that has no such key: `true` when the row has a stored
/// subtitle stream, else `false`, which is what Jellyfin's save writes for a
/// video it probed with none (`JsonDefaults` skips nulls only). The stream
/// rows are the ones the probe saved, after the library's embedded-subtitle
/// filter, and the external subtitle files, so the value is the one the probe
/// would have stored. A row that holds the key (an adopted Jellyfin row, or
/// one a probe wrote since gl-1632) is left alone, and so is a `Data` that is
/// not a JSON object; a row with no (or an empty) `Data` gets one holding just
/// the key, and a key holding `null` is set, as
/// `MediaStreamRepository::sync_has_subtitles` treats them.
///
/// Ferrofin's DTOs and its `HasSubtitles` filter take subtitle presence from
/// the stream rows, so nothing Ferrofin serves changes and no snapshot is
/// taken. Each partition
/// of `REPAIR_PARTITION` rowids is one `UPDATE`, which takes the write lock
/// before it reads and re-checks each row, so a row the previous version saves
/// meanwhile is never overwritten; one it saves without the key after this
/// ran waits for its next probe. Runs once per database (`FerrofinMeta`); an
/// interrupted pass runs again from the start on the next boot.
///
/// Returns the rows written.
///
/// # Errors
/// Returns [`ServiceError`] if a read or a partition's write fails; the
/// partitions written before stay, and the next boot runs it again.
pub async fn store_has_subtitles(db: &Database) -> Result<u64, ServiceError> {
    store_has_subtitles_in_partitions(db, REPAIR_PARTITION).await
}

/// One partition of [`store_has_subtitles`]: the video rows with a rowid in
/// `[?1, ?2]` whose `Data` has no `HasSubtitles` value, `?3` being the
/// subtitle `StreamType`. `+"Type"` keeps it on a rowid range seek, never a
/// scan of the `Type` indexes (`EXPLAIN QUERY PLAN` pinned by
/// `the_partition_update_seeks_the_rowid_range`). The `CASE` reads the key
/// only from a `Data` that parses as an object: the JSON functions raise on
/// malformed input, which would fail the statement.
fn has_subtitles_update_sql() -> String {
    let videos = crate::extra_owners_repository::VIDEO_TYPES;
    format!(
        r#"UPDATE "BaseItems"
           SET "Data" = json_set(coalesce(nullif("Data", ''), '{{}}'), '$.HasSubtitles',
                 json(CASE WHEN EXISTS (SELECT 1 FROM "MediaStreamInfos" s
                                        WHERE s."ItemId" = "BaseItems"."Id"
                                          AND s."StreamType" = ?3)
                           THEN 'true' ELSE 'false' END))
           WHERE rowid BETWEEN ?1 AND ?2 AND +"Type" IN ({videos})
             AND CASE WHEN json_valid(coalesce(nullif("Data", ''), '{{}}'))
                 THEN json_type(coalesce(nullif("Data", ''), '{{}}')) = 'object'
                      AND coalesce(json_type(coalesce(nullif("Data", ''), '{{}}'),
                                             '$.HasSubtitles'), 'null') = 'null'
                 ELSE 0 END"#
    )
}

/// [`store_has_subtitles`], `partition` rowids per write.
async fn store_has_subtitles_in_partitions(
    db: &Database,
    partition: i64,
) -> Result<u64, ServiceError> {
    if !once_on_sqlite(db, HAS_SUBTITLES_STORED).await? {
        return Ok(0);
    }
    let (first, last): (Option<i64>, Option<i64>) = sql::query_as(
        r#"SELECT (SELECT min(rowid) FROM "BaseItems"), (SELECT max(rowid) FROM "BaseItems")"#,
    )
    .fetch_one(db.pool())
    .await
    .map_err(db_err)?;
    let sql = has_subtitles_update_sql();
    let mut stored = 0;
    if let (Some(mut from), Some(last)) = (first, last) {
        loop {
            let to = from.saturating_add(partition - 1).min(last);
            stored += sql::query(sql::AssertSqlSafe(sql.as_str()))
                .bind(from)
                .bind(to)
                .bind(i32::from(
                    ferrofin_db::enums::MediaStreamTypeEntity::Subtitle,
                ))
                .execute(db.writer())
                .await
                .map_err(db_err)?
                .rows_affected();
            if to >= last {
                break;
            }
            from = to + 1;
        }
    }
    done(db, HAS_SUBTITLES_STORED).await?;
    Ok(stored)
}

/// [`store_has_subtitles`] and its log line, for the composition root. A
/// failure is a warning and never stops the boot: Ferrofin reads subtitle
/// presence from the stream rows, and the next boot runs it again. Returns
/// whether it succeeded.
pub async fn run_store_has_subtitles(db: &Database) -> bool {
    let result = store_has_subtitles(db).await;
    match &result {
        Ok(0) => {}
        Ok(rows) => tracing::info!(
            rows,
            "backfilled HasSubtitles on videos an earlier version probed, from their stored \
             subtitle streams"
        ),
        Err(err) => tracing::warn!(
            %err,
            "could not store HasSubtitles on videos an earlier version probed; the next boot \
             runs it again"
        ),
    }
    result.is_ok()
}

#[cfg(test)]
mod has_subtitles_tests {
    use ferrofin_db::enums::MediaStreamTypeEntity;
    use ferrofin_model::data::BaseItemKind;

    use super::*;
    use crate::test_support::{seed_item, test_db};

    async fn seed(db: &Database, kind: BaseItemKind, data: Option<&str>) -> Uuid {
        let id = Uuid::new_v4();
        seed_item(db, id, kind).await;
        sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(data)
            .execute(db.writer())
            .await
            .unwrap();
        id
    }

    /// A stream row of `stream_type` (`MediaStreamTypeEntity`'s value).
    async fn seed_stream(db: &Database, item: Uuid, index: i64, stream_type: i32, external: bool) {
        sql::query(
            r#"INSERT INTO "MediaStreamInfos"
               ("ItemId", "StreamIndex", "StreamType", "IsDefault", "IsExternal", "IsForced")
               VALUES (?1, ?2, ?3, 0, ?4, 0)"#,
        )
        .bind(guid_to_db(item))
        .bind(index)
        .bind(stream_type)
        .bind(external)
        .execute(db.writer())
        .await
        .unwrap();
    }

    async fn data(db: &Database, id: Uuid) -> Option<String> {
        sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    const SUBTITLE: i32 = 2;
    const AUDIO: i32 = 0;

    /// Every video kind without the key (or with it `null`, or with an empty
    /// `Data`) gets it from its stream rows (an embedded or an external
    /// subtitle, or none), keeping every other key and value of its `Data`;
    /// rows that hold the key, other kinds, and a `Data` that is not a JSON
    /// object are left as they are. Partitions of two rowids cover rows spread
    /// over several of them.
    #[tokio::test]
    async fn videos_without_the_key_get_it_from_their_subtitle_rows() {
        assert_eq!(i32::from(MediaStreamTypeEntity::Subtitle), SUBTITLE);
        assert_eq!(i32::from(MediaStreamTypeEntity::Audio), AUDIO);
        let db = test_db().await;
        let movie = seed(
            &db,
            BaseItemKind::Movie,
            Some(r#"{"VideoType":"VideoFile","IsHD":true}"#),
        )
        .await;
        seed_stream(&db, movie, 0, AUDIO, false).await;
        seed_stream(&db, movie, 1, SUBTITLE, false).await;
        let episode = seed(&db, BaseItemKind::Episode, Some("{}")).await;
        seed_stream(&db, episode, 3, SUBTITLE, true).await;
        let video = seed(
            &db,
            BaseItemKind::Video,
            Some(r#"{"VideoType":"VideoFile"}"#),
        )
        .await;
        seed_stream(&db, video, 0, AUDIO, false).await;
        let music_video = seed(&db, BaseItemKind::MusicVideo, None).await;
        seed_stream(&db, music_video, 2, SUBTITLE, false).await;
        let trailer = seed(&db, BaseItemKind::Trailer, None).await;
        let empty = seed(&db, BaseItemKind::Episode, Some("")).await;
        seed_stream(&db, empty, 0, SUBTITLE, true).await;
        let null = seed(&db, BaseItemKind::Movie, Some(r#"{"HasSubtitles":null}"#)).await;
        // Jellyfin's own value, even where the stream rows say otherwise.
        let adopted = seed(&db, BaseItemKind::Movie, Some(r#"{"HasSubtitles":false}"#)).await;
        seed_stream(&db, adopted, 0, SUBTITLE, false).await;
        let audio = seed(&db, BaseItemKind::Audio, Some("{}")).await;
        seed_stream(&db, audio, 0, SUBTITLE, false).await;
        let broken = seed(&db, BaseItemKind::Movie, Some("{not json")).await;
        let array = seed(&db, BaseItemKind::Movie, Some("[]")).await;

        let stored = store_has_subtitles_in_partitions(&db, 2).await.unwrap();

        assert_eq!(stored, 7);
        let expected = [
            (
                movie,
                Some(r#"{"VideoType":"VideoFile","IsHD":true,"HasSubtitles":true}"#),
            ),
            (episode, Some(r#"{"HasSubtitles":true}"#)),
            (
                video,
                Some(r#"{"VideoType":"VideoFile","HasSubtitles":false}"#),
            ),
            (music_video, Some(r#"{"HasSubtitles":true}"#)),
            (trailer, Some(r#"{"HasSubtitles":false}"#)),
            (empty, Some(r#"{"HasSubtitles":true}"#)),
            (null, Some(r#"{"HasSubtitles":false}"#)),
            (adopted, Some(r#"{"HasSubtitles":false}"#)),
            (audio, Some("{}")),
            (broken, Some("{not json")),
            (array, Some("[]")),
        ];
        for (id, want) in expected {
            assert_eq!(data(&db, id).await.as_deref(), want, "{id}");
        }
    }

    /// The repair runs once per database: a video saved without the key
    /// after it ran waits for its next probe.
    #[tokio::test]
    async fn it_runs_once() {
        let db = test_db().await;
        let first = seed(&db, BaseItemKind::Movie, Some("{}")).await;
        assert_eq!(store_has_subtitles(&db).await.unwrap(), 1);
        assert_eq!(
            data(&db, first).await.as_deref(),
            Some(r#"{"HasSubtitles":false}"#)
        );
        let later = seed(&db, BaseItemKind::Movie, Some("{}")).await;
        assert_eq!(store_has_subtitles(&db).await.unwrap(), 0);
        assert_eq!(data(&db, later).await.as_deref(), Some("{}"));
    }

    /// A database with no video writes nothing and is marked done.
    #[tokio::test]
    async fn a_database_without_videos_writes_nothing_and_is_marked_done() {
        let db = test_db().await;
        seed(&db, BaseItemKind::Audio, Some("{}")).await;
        assert_eq!(store_has_subtitles(&db).await.unwrap(), 0);
        assert!(!once(&db, HAS_SUBTITLES_STORED).await.unwrap());
    }

    /// A partition whose write fails stops the pass with the error and
    /// leaves the repair due, so the next boot runs it again.
    #[tokio::test]
    async fn a_failed_write_leaves_the_repair_due() {
        let db = test_db().await;
        let movie = seed(&db, BaseItemKind::Movie, Some("{}")).await;
        sql::query(
            r#"CREATE TRIGGER "refuse" BEFORE UPDATE ON "BaseItems"
               BEGIN SELECT RAISE(ABORT, 'refused'); END"#,
        )
        .execute(db.writer())
        .await
        .unwrap();
        assert!(store_has_subtitles(&db).await.is_err());
        assert!(once(&db, HAS_SUBTITLES_STORED).await.unwrap());
        assert_eq!(data(&db, movie).await.as_deref(), Some("{}"));
    }

    /// Each partition's `UPDATE` seeks the rowid range, never a `Type` index,
    /// and probes each row's subtitle rows through the stream table's
    /// `(ItemId, StreamType)` index.
    #[tokio::test]
    async fn the_partition_update_seeks_the_rowid_range() {
        let db = test_db().await;
        let explain = format!("EXPLAIN QUERY PLAN {}", has_subtitles_update_sql());
        let plan: Vec<String> =
            sql::query_as::<(i64, i64, i64, String)>(sql::AssertSqlSafe(explain.as_str()))
                .bind(1_i64)
                .bind(2_i64)
                .bind(SUBTITLE)
                .fetch_all(db.pool())
                .await
                .unwrap()
                .into_iter()
                .map(|(_, _, _, detail)| detail)
                .collect();
        assert!(
            plan.iter()
                .any(|step| step
                    == "SEARCH BaseItems USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)"),
            "{plan:?}"
        );
        assert!(
            plan.iter().any(|step| step
                == "SEARCH s USING COVERING INDEX \
                    FerrofinIX_MediaStreamInfos_ItemId_StreamType (ItemId=? AND StreamType=?)"),
            "{plan:?}"
        );
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN")),
            "{plan:?}"
        );
    }
}

#[cfg(test)]
mod virtual_path_tests {
    use std::sync::Arc;

    use ferrofin_model::data::BaseItemKind;

    use super::*;
    use crate::test_support::{seed_folder_item, test_db};

    /// This server's directories: `/pd/data` and `/pd/metadata`.
    fn paths() -> VirtualPathExpander {
        VirtualPathExpander::from_paths(Arc::new(crate::FerrofinServerApplicationPaths::new(
            "/pd", "/pd/log", "/pd/c", "/pd/k", "/pd/w",
        )))
    }

    async fn seed(db: &Database, kind: BaseItemKind, path: &str) -> Uuid {
        let id = Uuid::new_v4();
        seed_folder_item(db, id, kind, "x", None).await;
        sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(path)
            .execute(db.writer())
            .await
            .unwrap();
        id
    }

    async fn seed_stream(db: &Database, item: Uuid, index: i64, path: Option<&str>) {
        sql::query(
            r#"INSERT INTO "MediaStreamInfos"
               ("ItemId", "StreamIndex", "StreamType", "IsDefault", "IsExternal", "IsForced", "Path")
               VALUES (?1, ?2, 2, 0, 1, 0, ?3)"#,
        )
        .bind(guid_to_db(item))
        .bind(index)
        .bind(path)
        .execute(db.writer())
        .await
        .unwrap();
    }

    async fn item_path(db: &Database, id: Uuid) -> Option<String> {
        sql::query_scalar(r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    async fn stream_paths(db: &Database, item: Uuid) -> Vec<Option<String>> {
        sql::query_scalar(
            r#"SELECT "Path" FROM "MediaStreamInfos" WHERE "ItemId" = ?1 ORDER BY "StreamIndex""#,
        )
        .bind(guid_to_db(item))
        .fetch_all(db.pool())
        .await
        .unwrap()
    }

    /// Every row under the data or metadata directory takes the form a save
    /// stores; everything else, and a second boot, stays as it is. The
    /// partition of 2 makes the `BaseItems` pass cross several partitions.
    #[tokio::test]
    async fn resolved_rows_under_this_servers_directories_are_stored_tokenised() {
        let db = test_db().await;
        let tokenised = [
            (
                BaseItemKind::Genre,
                "/pd/metadata/Genre/Rock",
                "%MetadataPath%/Genre/Rock",
            ),
            (
                BaseItemKind::Person,
                "/pd/metadata/People/A/Ann Lee",
                "%MetadataPath%/People/A/Ann Lee",
            ),
            (
                BaseItemKind::UserView,
                "/pd/metadata/views/ab12",
                "%MetadataPath%/views/ab12",
            ),
            (
                BaseItemKind::Folder,
                "/pd/data/playlists",
                "%AppDataPath%/playlists",
            ),
            (
                BaseItemKind::Playlist,
                "/pd/data/playlists/Mix",
                "%AppDataPath%/playlists/Mix",
            ),
            (
                BaseItemKind::Movie,
                "/pd/data/livetv/recordings/News.ts",
                "%AppDataPath%/livetv/recordings/News.ts",
            ),
        ];
        let mut expected = Vec::new();
        for (kind, stored, form) in tokenised {
            expected.push((seed(&db, kind, stored).await, Some(form.to_owned())));
        }
        for (kind, stored) in [
            // A library folder lives under the root, which is never tokenised.
            (
                BaseItemKind::CollectionFolder,
                Some("/pd/root/default/Movies"),
            ),
            (BaseItemKind::Movie, Some("/media/Movies/A.mkv")),
            // Only whole directories: a look-alike sibling stays.
            (BaseItemKind::Movie, Some("/pd/data-other/B.mkv")),
            (BaseItemKind::Playlist, Some("%AppDataPath%/playlists/Kept")),
            // Another spelling of the directory would read back differently.
            (BaseItemKind::Movie, Some("/PD/data/livetv/recordings/C.ts")),
            (BaseItemKind::Season, None),
        ] {
            let id = seed(&db, kind, stored.unwrap_or_default()).await;
            if stored.is_none() {
                sql::query(r#"UPDATE "BaseItems" SET "Path" = NULL WHERE "Id" = ?1"#)
                    .bind(guid_to_db(id))
                    .execute(db.writer())
                    .await
                    .unwrap();
            }
            expected.push((id, stored.map(ToOwned::to_owned)));
        }
        let movie = seed(&db, BaseItemKind::Movie, "/media/Movies/A.mkv").await;
        seed_stream(&db, movie, 0, None).await;
        seed_stream(&db, movie, 1, Some("/pd/metadata/library/cf/cf75/A.en.srt")).await;
        seed_stream(&db, movie, 2, Some("/media/Movies/A.fr.srt")).await;
        seed_stream(&db, movie, 3, Some("/pd/data/subtitles/A.de.srt")).await;

        assert_eq!(
            reverse_virtual_paths_in_partitions(&db, &paths(), 2)
                .await
                .unwrap(),
            8
        );
        for (id, path) in &expected {
            assert_eq!(&item_path(&db, *id).await, path);
        }
        assert_eq!(
            stream_paths(&db, movie).await,
            [
                None,
                Some("%MetadataPath%/library/cf/cf75/A.en.srt".to_owned()),
                Some("/media/Movies/A.fr.srt".to_owned()),
                Some("%AppDataPath%/subtitles/A.de.srt".to_owned()),
            ]
        );

        // Once per database: a row stored resolved after it ran stays so.
        let later = seed(&db, BaseItemKind::Studio, "/pd/metadata/Studio/S").await;
        assert_eq!(
            reverse_stored_virtual_paths(&db, &paths()).await.unwrap(),
            0
        );
        assert_eq!(
            item_path(&db, later).await.as_deref(),
            Some("/pd/metadata/Studio/S")
        );
    }

    /// The `(Path, rowid)` cursor: three rows sharing a path across a
    /// partition of 2 are all rewritten, and three that are never rewritten
    /// (a look-alike sibling) still end the pass.
    #[tokio::test]
    async fn rows_sharing_a_path_across_partitions_are_all_rewritten() {
        let db = test_db().await;
        let mut shared = Vec::new();
        for _ in 0..3 {
            shared.push(seed(&db, BaseItemKind::Movie, "/pd/data/livetv/recordings/A.ts").await);
            seed(&db, BaseItemKind::Movie, "/pd/data-other/B.ts").await;
        }

        assert_eq!(
            reverse_virtual_paths_in_partitions(&db, &paths(), 2)
                .await
                .unwrap(),
            3
        );
        for id in shared {
            assert_eq!(
                item_path(&db, id).await.as_deref(),
                Some("%AppDataPath%/livetv/recordings/A.ts")
            );
        }
    }

    /// A metadata directory configured under the data directory: `reverse`
    /// tries the data directory first, as upstream's `Replace` order does, and
    /// the row still reads back as stored.
    #[tokio::test]
    async fn a_metadata_directory_under_the_data_directory_takes_the_data_token() {
        let db = test_db().await;
        let app_paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            "/pd", "/pd/log", "/pd/c", "/pd/k", "/pd/w",
        ));
        app_paths.set_internal_metadata_path(Some("/pd/data/meta/"));
        let paths = VirtualPathExpander::from_paths(app_paths);
        let genre = seed(&db, BaseItemKind::Genre, "/pd/data/meta/Genre/Rock").await;

        assert_eq!(reverse_stored_virtual_paths(&db, &paths).await.unwrap(), 1);
        assert_eq!(
            item_path(&db, genre).await.as_deref(),
            Some("%AppDataPath%/meta/Genre/Rock")
        );
    }

    /// A partition whose write fails leaves the repair due; the next boot
    /// finishes it.
    #[tokio::test]
    async fn a_failed_write_leaves_the_repair_due() {
        let db = test_db().await;
        let genre = seed(&db, BaseItemKind::Genre, "/pd/metadata/Genre/Rock").await;
        sql::query(
            r#"CREATE TRIGGER "fail_path" BEFORE UPDATE OF "Path" ON "BaseItems"
               BEGIN SELECT RAISE(ABORT, 'disk full'); END"#,
        )
        .execute(db.writer())
        .await
        .unwrap();
        assert!(reverse_stored_virtual_paths(&db, &paths()).await.is_err());
        assert_eq!(
            item_path(&db, genre).await.as_deref(),
            Some("/pd/metadata/Genre/Rock")
        );

        sql::query(r#"DROP TRIGGER "fail_path""#)
            .execute(db.writer())
            .await
            .unwrap();
        assert_eq!(
            reverse_stored_virtual_paths(&db, &paths()).await.unwrap(),
            1
        );
        assert_eq!(
            item_path(&db, genre).await.as_deref(),
            Some("%MetadataPath%/Genre/Rock")
        );
    }

    /// The `BaseItems` read is a range seek on `IX_BaseItems_Path` in index
    /// order: no scan of the table and no sort.
    #[tokio::test]
    async fn the_base_items_read_seeks_the_path_index() {
        let db = test_db().await;
        let explain = format!(
            "EXPLAIN QUERY PLAN {}",
            virtual_path_candidates_sql("BaseItems", "Path")
        );
        let plan: Vec<String> =
            sql::query_as::<(i64, i64, i64, String)>(sql::AssertSqlSafe(explain.as_str()))
                .bind("/pd/data")
                .bind(i64::MIN)
                .bind("/pd/data]")
                .bind(2_i64)
                .fetch_all(db.pool())
                .await
                .unwrap()
                .into_iter()
                .map(|(_, _, _, detail)| detail)
                .collect();
        assert!(
            plan.iter()
                .all(|step| step.starts_with("SEARCH") && step.contains("IX_BaseItems_Path")),
            "{plan:?}"
        );
    }

    /// With no directories (the identity), nothing is read and the repair
    /// stays due.
    #[tokio::test]
    async fn the_identity_rewrites_nothing_and_leaves_the_repair_due() {
        let db = test_db().await;
        let genre = seed(&db, BaseItemKind::Genre, "/pd/metadata/Genre/Rock").await;
        assert_eq!(
            reverse_stored_virtual_paths(&db, &VirtualPathExpander::identity())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            reverse_stored_virtual_paths(&db, &paths()).await.unwrap(),
            1
        );
        assert_eq!(
            item_path(&db, genre).await.as_deref(),
            Some("%MetadataPath%/Genre/Rock")
        );
    }
}

#[cfg(test)]
mod program_data_tests {
    use ferrofin_model::data::BaseItemKind;
    use rstest::rstest;

    use super::*;
    use crate::test_support::{seed_folder_item, seed_named_user, test_db};

    const MOVIE: Uuid = Uuid::from_u128(0xa3);
    const PLAYLISTS: Uuid = Uuid::from_u128(0xa4);
    const USER: Uuid = Uuid::from_u128(0xa5);

    /// This server's directories under `program_data`, with the configuration
    /// directory inside it, as the Debian package has it.
    fn dirs(program_data: &Path) -> ProgramDataDirs {
        let dir = |name: &str| program_data.join(name).to_string_lossy().into_owned();
        ProgramDataDirs {
            root: dir("root"),
            metadata: dir("metadata"),
            data: dir("data"),
            config: format!("{}/", dir("config")),
        }
    }

    fn derivation(program_data: &Path) -> IdDerivation {
        IdDerivation::Jellyfin {
            program_data_path: Some(program_data.to_string_lossy().into_owned()),
        }
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    async fn seed(db: &Database, id: Uuid, kind: BaseItemKind, path: &str) {
        seed_folder_item(db, id, kind, "x", None).await;
        sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(path)
            .execute(db.writer())
            .await
            .unwrap();
    }

    async fn seed_image(db: &Database, item: Uuid, path: &str) {
        sql::query(
            r#"INSERT INTO "BaseItemImageInfos"
               ("Id", "ItemId", "Path", "ImageType", "DateModified", "Width", "Height")
               VALUES (?1, ?2, ?3, 0, '2026-01-01 00:00:00', 0, 0)"#,
        )
        .bind(guid_to_db(Uuid::new_v4()))
        .bind(guid_to_db(item))
        .bind(path)
        .execute(db.writer())
        .await
        .unwrap();
    }

    async fn item_path(db: &Database, id: Uuid) -> String {
        sql::query_scalar(r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.writer())
            .await
            .unwrap()
    }

    async fn image_paths(db: &Database) -> Vec<String> {
        sql::query_scalar(r#"SELECT "Path" FROM "BaseItemImageInfos" ORDER BY "Path""#)
            .fetch_all(db.writer())
            .await
            .unwrap()
    }

    /// A database written under `old`, served from `program_data`, with the
    /// moved files where this server keeps them.
    struct Moved {
        db: Database,
        temp: tempfile::TempDir,
        program_data: PathBuf,
        old: String,
        aggregate: Uuid,
        user_root: Uuid,
        library: Uuid,
    }

    impl Moved {
        fn pd(&self) -> String {
            self.program_data.to_string_lossy().into_owned()
        }

        async fn rebase(&self) -> Option<Rebased> {
            rebase_program_data_paths(
                &self.db,
                &derivation(&self.program_data),
                &dirs(&self.program_data),
            )
            .await
            .unwrap()
        }
    }

    /// Where the previous program data was, from this server's.
    #[derive(Debug, Clone, Copy)]
    enum Previous {
        /// Debian's `/var/lib/jellyfin`, adopted elsewhere. The documented
        /// migration copies, so the originals are still there.
        Elsewhere,
        /// The parent of this one: `/srv/ferrofin` moved to `/srv/ferrofin/data`.
        Parent,
        /// A child of this one: the deb's old `/var/lib/ferrofin/data` moved to
        /// `/var/lib/ferrofin`.
        Child,
        /// `--data-dir dB`, stored relative before every directory was made
        /// absolute (gl-1668).
        Relative,
        /// `--data-dir ./data`, the README's quick start, stored the same way.
        RelativeDot,
    }

    /// One row under `old` in each path column besides the item and image
    /// ones, with its file at the same place under `program_data`; the first
    /// two belong to the movie (`?2`).
    async fn seed_other_path_columns(db: &Database, old: &str, program_data: &Path) {
        for (statement, relative, of_movie) in [
            (
                r#"INSERT INTO "Chapters" ("ItemId", "ChapterIndex", "StartPositionTicks", "ImagePath")
                   VALUES (?2, 0, 0, ?1)"#,
                "metadata/library/cf/cf75/chapters/0.jpg",
                true,
            ),
            (
                r#"INSERT INTO "MediaStreamInfos"
                   ("ItemId", "StreamIndex", "StreamType", "IsDefault", "IsExternal", "IsForced", "Path")
                   VALUES (?2, 0, 2, 0, 1, 0, ?1)"#,
                "data/subtitles/cf75/0.srt",
                true,
            ),
            (
                r#"INSERT INTO "FerrofinLiveTvRecordings" ("Id", "ChannelId", "StartDate", "Path")
                   VALUES ('recording', 'channel', '2026-01-01 00:00:00', ?1)"#,
                "data/livetv/recordings/News.ts",
                false,
            ),
            (
                r#"INSERT INTO "FerrofinLiveTvListingProviders" ("Id", "Type", "Path", "Data")
                   VALUES ('guide', 'xmltv', ?1, '{}')"#,
                "data/guide.xml",
                false,
            ),
        ] {
            touch(&program_data.join(relative));
            let mut insert = sql::query(statement).bind(format!("{old}/{relative}"));
            if of_movie {
                insert = insert.bind(guid_to_db(MOVIE));
            }
            insert.execute(db.writer()).await.unwrap();
        }
    }

    /// The moved files under `program_data`, and for [`Previous::Elsewhere`]
    /// the original poster still under `old`.
    fn seed_files(program_data: &Path, old: &str, previous: Previous) {
        std::fs::create_dir_all(program_data.join("root/default/Movies")).unwrap();
        std::fs::create_dir_all(program_data.join("data/collections/Heist [boxset]")).unwrap();
        touch(&program_data.join("metadata/library/cf/cf75/poster.jpg"));
        // Where a prefix match that ignored component boundaries would send
        // the look-alike `metadata-other` row.
        touch(&program_data.join("metadata-other/poster.jpg"));
        if matches!(previous, Previous::Elsewhere) {
            // An original that still exists moves all the same: it may be
            // unreadable, and it may be deleted later.
            touch(Path::new(&format!(
                "{old}/metadata/library/cf/cf75/poster.jpg"
            )));
        }
    }

    async fn moved(previous: Previous) -> Moved {
        let temp = tempfile::tempdir().unwrap();
        // Nested so that `Previous::Parent` is `{old}/data`, where a rewrite
        // of the rewritten paths would land.
        let program_data = temp.path().join("srv/ferrofin/data");
        let old = match previous {
            Previous::Elsewhere => temp
                .path()
                .join("var/lib/jellyfin")
                .to_string_lossy()
                .into_owned(),
            Previous::Parent => program_data
                .parent()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            Previous::Child => program_data.join("data").to_string_lossy().into_owned(),
            Previous::Relative => "dB".to_owned(),
            Previous::RelativeDot => "./data".to_owned(),
        };
        let mode = derivation(&program_data);
        let root = program_data.join("root");
        let aggregate =
            crate::item_type_lookup::aggregate_folder_id(&mode, &root.to_string_lossy()).unwrap();
        let user_root = crate::item_type_lookup::user_root_folder_id(
            &mode,
            &root.join("default").to_string_lossy(),
        )
        .unwrap();
        let library = derive_item_id_with(
            &mode,
            BaseItemKind::CollectionFolder,
            &root.join("default/Movies").to_string_lossy(),
        )
        .unwrap();
        seed_files(&program_data, &old, previous);

        let db = test_db().await;
        seed(
            &db,
            aggregate,
            BaseItemKind::AggregateFolder,
            &format!("{old}/root"),
        )
        .await;
        seed(
            &db,
            user_root,
            BaseItemKind::UserRootFolder,
            &format!("{old}/root/default"),
        )
        .await;
        seed(
            &db,
            library,
            BaseItemKind::CollectionFolder,
            &format!("{old}/root/default/Movies"),
        )
        .await;
        seed(
            &db,
            MOVIE,
            BaseItemKind::Movie,
            "/srv/media/movies/Honeyland (2019)",
        )
        .await;
        seed(
            &db,
            PLAYLISTS,
            BaseItemKind::PlaylistsFolder,
            "%AppDataPath%/playlists",
        )
        .await;
        seed(
            &db,
            Uuid::from_u128(0xa6),
            BaseItemKind::BoxSet,
            &format!("{old}/data/collections/Heist [boxset]"),
        )
        .await;
        for path in [
            format!("{old}/metadata/library/cf/cf75/poster.jpg"),
            format!("{old}/metadata/library/gone/poster.jpg"),
            format!("{old}/metadata-other/poster.jpg"),
            "/srv/media/movies/Honeyland (2019)/fanart.jpg".to_owned(),
            "%MetadataPath%/library/ab/abcd/poster.jpg".to_owned(),
        ] {
            seed_image(&db, MOVIE, &path).await;
        }
        seed_other_path_columns(&db, &old, &program_data).await;
        Moved {
            db,
            temp,
            program_data,
            old,
            aggregate,
            user_root,
            library,
        }
    }

    #[rstest]
    #[case::elsewhere(Previous::Elsewhere)]
    #[case::into_a_subdirectory(Previous::Parent)]
    #[case::out_of_a_subdirectory(Previous::Child)]
    #[case::relative(Previous::Relative)]
    #[case::relative_dot(Previous::RelativeDot)]
    #[tokio::test]
    async fn rewrites_each_moved_path_once_where_its_file_is(#[case] previous: Previous) {
        let moved = moved(previous).await;
        let (old, pd) = (moved.old.clone(), moved.pd());

        let rebased = moved.rebase().await;

        assert_eq!(
            rebased,
            Some(Rebased {
                from: vec![old.clone()],
                rows: 9,
            })
        );
        for (table, column, relative) in [
            (
                "Chapters",
                "ImagePath",
                "metadata/library/cf/cf75/chapters/0.jpg",
            ),
            ("MediaStreamInfos", "Path", "data/subtitles/cf75/0.srt"),
            (
                "FerrofinLiveTvRecordings",
                "Path",
                "data/livetv/recordings/News.ts",
            ),
            ("FerrofinLiveTvListingProviders", "Path", "data/guide.xml"),
        ] {
            let stored: String = sql::query_scalar(sql::AssertSqlSafe(format!(
                r#"SELECT "{column}" FROM "{table}""#
            )))
            .fetch_one(moved.db.writer())
            .await
            .unwrap();
            assert_eq!(stored, format!("{pd}/{relative}"), "{table}.{column}");
        }
        assert_eq!(
            item_path(&moved.db, moved.aggregate).await,
            format!("{pd}/root")
        );
        assert_eq!(
            item_path(&moved.db, moved.user_root).await,
            format!("{pd}/root/default")
        );
        assert_eq!(
            item_path(&moved.db, moved.library).await,
            format!("{pd}/root/default/Movies")
        );
        assert_eq!(
            item_path(&moved.db, Uuid::from_u128(0xa6)).await,
            format!("{pd}/data/collections/Heist [boxset]")
        );
        assert_eq!(
            item_path(&moved.db, MOVIE).await,
            "/srv/media/movies/Honeyland (2019)"
        );
        assert_eq!(
            item_path(&moved.db, PLAYLISTS).await,
            "%AppDataPath%/playlists"
        );
        let mut expected = vec![
            format!("{pd}/metadata/library/cf/cf75/poster.jpg"),
            // No file at the new place: the row keeps its path.
            format!("{old}/metadata/library/gone/poster.jpg"),
            format!("{old}/metadata-other/poster.jpg"),
            "/srv/media/movies/Honeyland (2019)/fanart.jpg".to_owned(),
            "%MetadataPath%/library/ab/abcd/poster.jpg".to_owned(),
        ];
        expected.sort();
        assert_eq!(image_paths(&moved.db).await, expected);
        assert_eq!(moved.rebase().await, None, "a second start writes nothing");
    }

    #[tokio::test]
    async fn a_database_whose_aggregate_root_v1_4_already_repathed_is_still_rebased() {
        let moved = moved(Previous::Elsewhere).await;
        let pd = moved.pd();
        sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(moved.aggregate))
            .bind(format!("{pd}/root"))
            .execute(moved.db.writer())
            .await
            .unwrap();

        let rebased = moved.rebase().await;

        assert_eq!(
            rebased.map(|r| (r.from, r.rows)),
            Some((vec![moved.old.clone()], 8))
        );
        assert_eq!(
            item_path(&moved.db, moved.library).await,
            format!("{pd}/root/default/Movies")
        );
        assert!(
            image_paths(&moved.db)
                .await
                .contains(&format!("{pd}/metadata/library/cf/cf75/poster.jpg"))
        );
    }

    #[tokio::test]
    async fn a_second_start_writes_nothing() {
        let moved = moved(Previous::Elsewhere).await;
        moved.rebase().await;

        assert_eq!(moved.rebase().await, None);
    }

    #[tokio::test]
    async fn a_row_saved_after_the_plan_keeps_its_value() {
        let moved = moved(Previous::Elsewhere).await;
        let plan = plan_rebase(
            &moved.db,
            &derivation(&moved.program_data),
            &dirs(&moved.program_data),
        )
        .await
        .unwrap()
        .unwrap();
        // The previous version, still running, saves the library meanwhile.
        sql::query(r#"UPDATE "BaseItems" SET "Path" = '/saved/meanwhile' WHERE "Id" = ?1"#)
            .bind(guid_to_db(moved.library))
            .execute(moved.db.writer())
            .await
            .unwrap();

        let applied = apply_rebase(&moved.db, &plan).await.unwrap();

        assert_eq!(applied.map(|r| r.rows), Some(8));
        assert_eq!(
            item_path(&moved.db, moved.library).await,
            "/saved/meanwhile"
        );
        assert_eq!(
            apply_rebase(&moved.db, &plan).await.unwrap(),
            None,
            "a plan none of whose rows still holds the path read rewrites nothing"
        );
    }

    #[tokio::test]
    async fn a_copy_left_under_this_server_s_directories_keeps_its_row() {
        // `/var/lib/ferrofin/data` copied, not moved, to `/var/lib/ferrofin`:
        // the old copy sits inside this server's data directory and works.
        let moved = moved(Previous::Child).await;
        let left = format!("{}/metadata/library/cf/cf75/poster.jpg", moved.old);
        touch(Path::new(&left));

        moved.rebase().await;

        assert!(image_paths(&moved.db).await.contains(&left));
    }

    #[tokio::test]
    async fn rows_under_two_previous_directories_are_each_rebased() {
        // Adopted from Jellyfin, then the Ferrofin data directory moved too:
        // the library folder names the second directory.
        let moved = moved(Previous::Elsewhere).await;
        let pd = moved.pd();
        let second = "/var/lib/ferrofin/data";
        sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(moved.library))
            .bind(format!("{second}/root/default/Movies"))
            .execute(moved.db.writer())
            .await
            .unwrap();
        seed_image(
            &moved.db,
            MOVIE,
            &format!("{second}/metadata/library/cf/cf75/poster.jpg"),
        )
        .await;

        let rebased = moved.rebase().await.unwrap();

        let mut from = vec![moved.old.clone(), second.to_owned()];
        from.sort();
        assert_eq!(rebased.from, from);
        assert_eq!(
            item_path(&moved.db, moved.library).await,
            format!("{pd}/root/default/Movies")
        );
        let poster = format!("{pd}/metadata/library/cf/cf75/poster.jpg");
        let images = image_paths(&moved.db).await;
        assert_eq!(images.iter().filter(|path| **path == poster).count(), 2);
    }

    #[tokio::test]
    async fn a_database_with_legacy_lowercase_ids_is_not_found_moved() {
        let moved = moved(Previous::Elsewhere).await;

        let rebased = rebase_program_data_paths(
            &moved.db,
            &IdDerivation::LegacyLowercase,
            &dirs(&moved.program_data),
        )
        .await
        .unwrap();

        assert_eq!(rebased, None);
    }

    #[tokio::test]
    async fn a_server_that_did_not_move_writes_nothing() {
        let moved = moved(Previous::Elsewhere).await;
        let pd = moved.pd();
        sql::query(
            r#"UPDATE "BaseItems" SET "Path" = ?1 || substr("Path", length(?2) + 1)
               WHERE substr("Path", 1, length(?2) + 1) = ?2 || '/'"#,
        )
        .bind(&pd)
        .bind(&moved.old)
        .execute(moved.db.writer())
        .await
        .unwrap();

        assert_eq!(moved.rebase().await, None);
        assert!(
            image_paths(&moved.db).await.contains(&format!(
                "{}/metadata/library/cf/cf75/poster.jpg",
                moved.old
            )),
            "paths under a directory no root row names are not this repair's"
        );
    }

    #[tokio::test]
    async fn a_root_row_outside_a_program_data_layout_is_no_evidence_of_a_move() {
        let moved = moved(Previous::Elsewhere).await;
        for (id, path) in [
            (moved.aggregate, "/srv/library"),
            (moved.user_root, "/srv/library/default"),
            (moved.library, "/srv/Movies"),
        ] {
            sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(path)
                .execute(moved.db.writer())
                .await
                .unwrap();
        }

        assert_eq!(moved.rebase().await, None);
        assert_eq!(item_path(&moved.db, moved.aggregate).await, "/srv/library");
    }

    /// A data directory of `""` stored `root/default/…`: its previous
    /// directory is empty, which would put every stored path under it.
    #[tokio::test]
    async fn an_empty_previous_directory_is_no_evidence_of_a_move() {
        let moved = moved(Previous::Elsewhere).await;
        for (id, path) in [
            (moved.aggregate, "root"),
            (moved.user_root, "root/default"),
            (moved.library, "root/default/Movies"),
        ] {
            sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(path)
                .execute(moved.db.writer())
                .await
                .unwrap();
        }

        let previous = previous_program_data_dirs(
            &moved.db,
            &derivation(&moved.program_data),
            &dirs(&moved.program_data),
        )
        .await
        .unwrap();
        assert!(previous.is_empty(), "{previous:?}");
        assert_eq!(moved.rebase().await, None);
        assert_eq!(
            item_path(&moved.db, moved.library).await,
            "root/default/Movies"
        );
    }

    #[tokio::test]
    async fn a_library_row_whose_id_is_not_its_name_s_is_no_evidence_of_a_move() {
        let moved = moved(Previous::Elsewhere).await;
        for id in [moved.aggregate, moved.user_root, moved.library] {
            sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .execute(moved.db.writer())
                .await
                .unwrap();
        }
        seed(
            &moved.db,
            Uuid::from_u128(0xa7),
            BaseItemKind::CollectionFolder,
            &format!("{}/root/default/Movies", moved.old),
        )
        .await;

        assert_eq!(moved.rebase().await, None);
    }

    #[tokio::test]
    async fn profile_images_move_under_the_folder_name_they_were_saved_with() {
        let moved = moved(Previous::Elsewhere).await;
        let pd = moved.pd();
        // Renamed since: the folder still has the name the image was saved under.
        seed_named_user(&moved.db, USER, "giles").await;
        // Whose image was never copied.
        seed_named_user(&moved.db, Uuid::from_u128(0xa8), "nobody").await;
        touch(&moved.program_data.join("config/users/gilesw/profile.png"));
        // Debian's `/etc/jellyfin`, copied: the original is still there.
        let etc = moved.temp.path().join("etc/jellyfin/users");
        let (copied, missing) = (
            etc.join("gilesw/profile.png")
                .to_string_lossy()
                .into_owned(),
            etc.join("nobody/profile.png")
                .to_string_lossy()
                .into_owned(),
        );
        touch(Path::new(&copied));
        for (user, path) in [(USER, &copied), (Uuid::from_u128(0xa8), &missing)] {
            sql::query(
                r#"INSERT INTO "ImageInfos" ("LastModified", "Path", "UserId") VALUES ('2026-01-01', ?1, ?2)"#,
            )
            .bind(path)
            .bind(guid_to_db(user))
            .execute(moved.db.writer())
            .await
            .unwrap();
        }

        moved.rebase().await;

        let paths: Vec<String> =
            sql::query_scalar(r#"SELECT "Path" FROM "ImageInfos" ORDER BY "Path""#)
                .fetch_all(moved.db.writer())
                .await
                .unwrap();
        let mut expected = vec![missing, format!("{pd}/config/users/gilesw/profile.png")];
        expected.sort();
        assert_eq!(paths, expected);
    }
}

#[cfg(test)]
mod playlist_container_tests {
    use std::sync::Arc;

    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::system::ServerApplicationPaths;

    use super::*;
    use crate::test_support::{
        item_repository_over, library_manager_over, seed_named_item, seed_video_item,
        set_item_path, test_db,
    };

    const KEY: &str = "playlist_containers_expanded_v1";

    async fn media_type(db: &Database, id: Uuid) -> Option<String> {
        sql::query_scalar(r#"SELECT "MediaType" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    /// A write goes ahead only over the entries its plan read: an entry the
    /// previous version added in between leaves the playlist as it was. A
    /// playlist with no folder yet holds the marker back until it has one,
    /// and a playlist the scan found in a library is never changed. An empty
    /// playlist takes `CreatePlaylist`'s default, `Audio`.
    #[tokio::test]
    async fn a_playlist_changed_meanwhile_or_with_no_folder_waits_for_the_next_boot() {
        let db = test_db().await;
        let root = tempfile::tempdir().unwrap();
        let paths: Arc<dyn ServerApplicationPaths> =
            Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
                root.path(),
                root.path().join("log"),
                root.path().join("config"),
                root.path().join("cache"),
                root.path().join("web"),
            ));
        let manager = crate::FerrofinPlaylistManager::new(
            db.clone(),
            library_manager_over(db.clone()),
            item_repository_over(db.clone()),
            Arc::clone(&paths),
        );
        let (made, scanned, unfiled, movie) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for (id, name) in [(made, "Made"), (scanned, "Scanned"), (unfiled, "Unfiled")] {
            seed_named_item(&db, id, BaseItemKind::Playlist, name).await;
        }
        let in_playlists = |name: &str| format!("{}/playlists/{name}", paths.data_path());
        assert!(manager.in_playlists_folder(&in_playlists("Made")));
        assert!(!manager.in_playlists_folder(&format!("{}/playlists", paths.data_path())));
        assert!(!manager.in_playlists_folder(&format!("{}/playlists2/Made", paths.data_path())));
        set_item_path(&db, made, &in_playlists("Made")).await;
        let library = root.path().join("media/Scanned").display().to_string();
        set_item_path(&db, scanned, &library).await;
        seed_video_item(&db, movie, BaseItemKind::Movie).await;

        let plan = manager
            .saved_container_plan(made, Uuid::nil())
            .await
            .unwrap()
            .expect("a media type is owed");
        assert!(plan.stamps() && !plan.expands());
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, 0, ?2, 0)"#,
        )
        .bind(guid_to_db(made))
        .bind(guid_to_db(movie))
        .execute(db.writer())
        .await
        .unwrap();
        assert!(!manager.apply_saved_container_plan(&plan).await.unwrap());
        // A save stores `Unknown` for no media type, as `BaseItemMapper` does.
        assert_eq!(media_type(&db, made).await.as_deref(), Some("Unknown"));

        let ran = expand_saved_playlist_containers(&db, &manager)
            .await
            .unwrap();
        assert_eq!(
            ran,
            ExpandedPlaylists {
                expanded: 0,
                stamped: 1,
                pending: 1
            }
        );
        assert_eq!(media_type(&db, made).await.as_deref(), Some("Video"));
        assert_eq!(media_type(&db, scanned).await.as_deref(), Some("Unknown"));
        assert!(db.meta_get(KEY).await.unwrap().is_none());

        set_item_path(&db, unfiled, &in_playlists("Unfiled")).await;
        let ran = expand_saved_playlist_containers(&db, &manager)
            .await
            .unwrap();
        assert_eq!(
            ran,
            ExpandedPlaylists {
                expanded: 0,
                stamped: 1,
                pending: 0
            }
        );
        assert_eq!(media_type(&db, unfiled).await.as_deref(), Some("Audio"));
        assert!(db.meta_get(KEY).await.unwrap().is_some());
        assert_eq!(
            expand_saved_playlist_containers(&db, &manager)
                .await
                .unwrap(),
            ExpandedPlaylists::default()
        );
    }
}
