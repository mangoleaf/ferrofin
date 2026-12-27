//! Playlists the library scan resolves off disk — port of `PlaylistResolver`
//! (`Emby.Server.Implementations/Library/Resolvers/PlaylistResolver.cs`) and
//! of the local readers of a resolved playlist: a playlist folder's
//! `playlist.xml` (`PlaylistXmlProvider`: the item's fields, members, shares
//! and media type), a playlist file's own entries (`PlaylistItemsProvider`).
//!
//! A folder's `playlist.xml` is read with the item's other local readers
//! ([`read_folder_xml`]), its fields merged as an NFO's are; its members and
//! shares are merged once the row is saved
//! ([`LibraryScanner::read_playlist`]), by `PlaylistMetadataService.
//! MergeData`'s rule (`ferrofin_providers::container_xml`), and only then is
//! the file written back, where the library lets its saver write
//! (`PlaylistXmlSaver`).
//!
//! An entry that names no stored item is no member, and an unchanged file is
//! not read again, so a playlist is read only once everything the scan is to
//! store is stored: the walk comes to the playlists last, and a refresh it
//! serves before that leaves it a playlist that names something not stored
//! yet ([`LibraryScanner::leaves_playlist`]). It is stamped as refreshed once
//! its members are written. So however a scan ends early, each playlist was
//! read whole, or is read by the next scan.
//!
//! What a later scan stores (another library's or folder's items, a file
//! copied in after the playlist) joins the playlist then
//! ([`LibraryScanner::add_missing_entries`], gl-2290): the playlist keeps the
//! entries that named nothing ([`crate::missing_entries_repository`]), and a scan that
//! comes to it looks those up without reading its file. A scan of only the
//! library or folder that stores them does not come to it: the next scan that
//! does adds them.
//!
//! ACCEPTED DIVERGENCE (upstream bug, not ported): where Jellyfin 12.2 saves
//! a playlist's XML metadata — a library whose metadata savers are unset, as
//! one made through the API is (`IsSaverEnabledForItem`) — it leaves every
//! scanned playlist FILE empty. Its first save writes a `<name>.xml` sidecar
//! beside the file (`Playlist.IsSaveLocalMetadataEnabled` is always true)
//! with no `<PlaylistItems>` — `BaseXmlSaver` writes members only for a
//! playlist that is no file — and `PlaylistXmlProvider`, ordered before
//! `PlaylistItemsProvider`, then reads that sidecar, has metadata, and ends
//! the local readers before the file's entries are read (measured live).
//! Without the sidecar it fills the members from the file, as here. Here a
//! playlist file's members always come from the file, and a sidecar beside
//! it is never read for them.
//!
//! ACCEPTED DIVERGENCE (upstream bug, not ported): once `PlaylistItemsProvider`
//! has read a playlist file, 12.2's `PlaylistMetadataService.MergeData`
//! copies the reader's `PlaylistMediaType` — the `Unknown` of the fresh
//! `Playlist` it returns — over the resolver's `Audio` (measured live: the
//! `MediaType` column and `Data` turn `Unknown`). A playlist file keeps
//! `Audio` here.
//!
//! ACCEPTED DIVERGENCE (upstream bug, not ported): a refresh that keeps
//! metadata merges what a reader found into the stored members with
//! `DistinctBy(ItemId ?? Path ?? "")`. A `playlist.xml` entry carries a path
//! and the stored members an id, so the keys never meet: every stored member
//! is appended again after the XML's, and path-less `<ItemId>` entries all
//! share the key `""` and collapse into one. Here entries are told apart by
//! the item they resolve to, whatever named it.
//!
//! `PlaylistResolver` has `ResolverPriority.First`, so it answers before any
//! artist, album, series, movie or audio resolver:
//! - a DIRECTORY whose name contains `[playlist]` (any case; the marker is
//!   cut from the name), or that holds a `playlist.xml`, is a playlist in any
//!   library. `Playlist` loads and validates no children, so nothing inside
//!   it is resolved;
//! - a FILE with a playlist extension in a music or untyped library is a
//!   playlist named after the file, `IsInMixedFolder`, `PlaylistMediaType`
//!   `Audio`.
//!
//! Both are `OpenAccess` and owned by nobody. The resolver's third arm, any
//! directory in the internal `PlaylistsFolder`, keeps Jellyfin's walk of
//! `{data}/playlists` from pruning an API playlist whose `playlist.xml` is
//! gone. Ferrofin never walks that folder: its API playlists are database
//! rows, each with its folder there, which no scan reads or prunes.

use std::path::Path;

use chrono::{DateTime, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_model::entities_media::PlaylistUserPermissions;
use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_model::io::{FileSystemEntryInfo, FileSystemEntryType};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::ScanTarget;
use ferrofin_traits::persistence::{PlaylistMember, ScannedPlaylist};
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
use uuid::Uuid;

use super::{
    LaneRefresh, LibraryScanner, LocalNfo, PlanCtx, Planned, PriorityLane, ScanPasses, ScanRun,
    entry_name, file_stem, lock_late, off_runtime,
};
use crate::missing_entries_repository as missing_entries;

/// `PlaylistResolver`'s directory marker, matched case-insensitively.
const FOLDER_MARKER: &str = "[playlist]";

/// The name `dir` resolves with as a playlist folder, or `None` when it is
/// none — the directory arm of `PlaylistResolver.Resolve`. `holds_xml` is
/// asked only when the name alone does not decide.
pub(super) fn playlist_folder_name(dir: &str, holds_xml: impl FnOnce() -> bool) -> Option<String> {
    crate::resolvers::marked_folder_name(dir, FOLDER_MARKER, holds_xml)
}

/// Whether a folder's `entries` hold a `playlist.xml` — `filePaths.Any(f =>
/// f.EndsWith("playlist.xml", OrdinalIgnoreCase))` over its FILES.
///
/// ACCEPTED DIVERGENCE (upstream bug, not ported): a `<stem>.xml` beside a
/// playlist file `<stem>.m3u` is that file's metadata sidecar
/// (`PlaylistXmlSaver.GetSavePath`), which Jellyfin itself writes into the
/// library. Upstream's suffix test takes the one beside `playlist.m3u` or
/// `Road Trip Playlist.m3u` for a playlist folder's own, and the album folder
/// holding it — tracks and all — becomes an empty playlist on the next scan.
/// Such a sidecar does not count here.
pub(super) fn holds_playlist_xml(entries: &[FileSystemEntryInfo]) -> bool {
    let files = || {
        entries
            .iter()
            .filter(|entry| entry.type_ != FileSystemEntryType::Directory)
    };
    files().any(|entry| {
        entry_name(&entry.path)
            .to_ascii_lowercase()
            .ends_with("playlist.xml")
            && !files().any(|other| {
                is_playlist_file(&other.path)
                    && Path::new(&other.path).with_extension("xml") == Path::new(&entry.path)
            })
    })
}

/// Whether `path` is a playlist file (`Playlist.SupportedExtensions`, any
/// case) — which the file arm claims before `AudioResolver` would take a
/// `.pls` as a track.
pub(super) fn is_playlist_file(path: &str) -> bool {
    ferrofin_providers::is_playlist_file(path)
}

/// What a playlist folder's `playlist.xml` gave besides the item's fields,
/// merged once every row is saved.
#[derive(Debug, Default)]
pub(super) struct PlaylistXmlRead {
    /// `<PlaylistItems>`, in file order.
    pub(super) members: Vec<PlaylistMember>,
    /// `<Shares>`, in file order.
    pub(super) shares: Vec<PlaylistUserPermissions>,
    /// `<LockData>true`: `isLocalLocked`, under which the merge replaces.
    pub(super) locked: bool,
}

/// A playlist the walk saved whose local readers this refresh runs.
#[derive(Debug)]
pub(super) struct DuePlaylist {
    /// The playlist.
    pub(super) id: Uuid,
    /// Its file or folder.
    pub(super) path: String,
    /// Whether what the readers return replaces the stored members and
    /// shares.
    pub(super) replace: bool,
    /// A folder's `playlist.xml`, when the item's refresh read it; `None`
    /// for a file, whose entries are read here.
    pub(super) xml: Option<PlaylistXmlRead>,
    /// The `DateLastRefreshed` it is owed once its members are written.
    pub(super) stamp: Option<DateTime<Utc>>,
    /// The edits recorded before its stored row was read
    /// ([`PriorityLane::edit_mark`]).
    pub(super) edit_mark: u64,
}

/// Whether a refresh with `options` replaces a playlist's members with what
/// its reader returned (`RefreshWithProviders`' `shouldReplace`, `Metadata
/// Service.cs:914-917`) rather than putting them first and keeping the
/// stored ones after (`PlaylistMetadataService.MergeData`).
pub(super) fn replaces_members(options: &MetadataRefreshOptions) -> bool {
    let mode = options.metadata_refresh_mode;
    let past_validation = matches!(
        mode,
        MetadataRefreshMode::Default | MetadataRefreshMode::FullRefresh
    );
    (past_validation && options.replace_all_metadata)
        || (mode == MetadataRefreshMode::Default && !options.replace_all_metadata)
}

/// The physical locations `PlaylistItemsProvider` resolves entries in: those
/// of every library with a collection type, other than box sets (`livetv`
/// and `playlists` have no `CollectionTypeOptions`).
fn member_roots(folders: &[VirtualFolderInfo]) -> Vec<String> {
    folders
        .iter()
        .filter(|folder| {
            !matches!(
                folder.collection_type,
                None | Some(CollectionTypeOptions::mixed | CollectionTypeOptions::boxsets)
            )
        })
        .flat_map(|folder| folder.locations.iter().cloned())
        .collect()
}

/// A playlist folder's `<PlaylistMediaType>` (`PlaylistXmlParser`), one of
/// `MediaType`'s names, or `Unknown`.
fn folder_media_type(dir: &str) -> &'static str {
    let declared = std::fs::read(ferrofin_providers::playlist_xml_path(dir, false))
        .ok()
        .and_then(|bytes| {
            ferrofin_providers::parse_container_xml(
                &ferrofin_providers::decode_playlist(&bytes),
                BaseItemKind::Playlist,
                &[],
            )
        })
        .and_then(|xml| xml.playlist_media_type);
    ferrofin_providers::playlist_media_type(declared.as_deref())
}

/// `PlaylistXmlProvider` among the scan's local readers: a playlist folder's
/// `playlist.xml`, merged into `entity` as `RefreshWithProviders` merges a
/// local result into `temp` (`MergeData(localItem, temp, [], false, true)`):
/// its title, when not blank, names the playlist, and its other values fill
/// what the row lacks. `None` for a playlist file, or a folder whose file is
/// missing or not well-formed (`HasMetadata` false).
pub(super) async fn read_folder_xml(entity: &mut BaseItemEntity) -> Option<LocalNfo> {
    use ferrofin_providers::metadata_merge::{MetadataResult, merge_data};
    // A folder with no `playlist.xml` has nothing to say (`GetXmlFile`).
    let file = ferrofin_providers::container_xml::local_file(entity).await?;
    let keys: Vec<String> = ferrofin_providers::external_id_infos(BaseItemKind::Playlist)
        .into_iter()
        .filter_map(|info| info.key)
        .collect();
    let xml =
        ferrofin_providers::container_xml::read(&file.path, BaseItemKind::Playlist, &keys).await?;
    let name = xml
        .item
        .item
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let mut target = MetadataResult::of(std::mem::take(entity));
    merge_data(&xml.item, &mut target, &[], false, true);
    *entity = target.item;
    if let Some(name) = name {
        entity.name = Some(name);
    }
    let local = xml.item;
    Some(LocalNfo {
        people: local.people.unwrap_or_default(),
        ids: local
            .provider_ids
            .into_iter()
            .filter(|(_, value)| !value.trim().is_empty())
            .collect(),
        found: true,
        is_locked: local.item.is_locked,
        locked_fields: local.locked_fields,
        artwork: super::artwork::NfoArtwork::default(),
        playlist: Some(PlaylistXmlRead {
            members: xml
                .children
                .into_iter()
                .map(|child| PlaylistMember {
                    item_id: child
                        .item_id
                        .as_deref()
                        .and_then(|id| Uuid::parse_str(id).ok()),
                    path: child.path,
                    not_found: false,
                })
                .collect(),
            shares: xml.shares,
            locked: local.item.is_locked,
        }),
    })
}

/// Whether the playlist at `path` is a file (`Playlist.IsPlaylistFile`: an
/// extension, and no directory).
fn is_file_playlist(path: &str) -> bool {
    Path::new(path).extension().is_some() && !Path::new(path).is_dir()
}

/// What `PlaylistItemsProvider` returns for the playlist file at `path`, or
/// `None` when it has nothing (`HasMetadata` false), which leaves the stored
/// members as they are. A folder's members are its `playlist.xml`'s
/// ([`read_folder_xml`]).
fn read_members(path: &str, roots: &[String]) -> Option<Vec<PlaylistMember>> {
    if !is_file_playlist(path) || !is_playlist_file(path) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let entries =
        ferrofin_providers::read_playlist_file(path, &ferrofin_providers::decode_playlist(&bytes));
    let member = |entry: &std::path::PathBuf| {
        let entry = entry.to_string_lossy();
        let found = member_path(&entry, roots);
        PlaylistMember {
            item_id: None,
            not_found: found.is_none(),
            path: Some(found.unwrap_or_else(|| entry.into_owned())),
        }
    };
    Some(entries.iter().map(member).collect())
}

/// `PlaylistItemsProvider.TryResolvePlaylistItem`'s file half: the entry when
/// it exists — as written, else in the other Unicode normal form
/// (`TryNormalizePath`) — and lies under a library location (an
/// `OrdinalIgnoreCase` prefix test); the item lookup is the store's.
fn member_path(entry: &str, roots: &[String]) -> Option<String> {
    let path = missing_entries::forms(entry)
        .into_iter()
        .find(|form| Path::new(form).is_file())?;
    let upper = ferrofin_util::string_extensions::ordinal_ignore_case_key(&path);
    roots
        .iter()
        .any(|root| {
            upper.starts_with(&ferrofin_util::string_extensions::ordinal_ignore_case_key(
                root,
            ))
        })
        .then_some(path)
}

impl LibraryScanner {
    /// Plans the playlist `PlaylistResolver` makes of `path`: a playlist
    /// file (`folder` `None`), or the folder named `folder`.
    pub(super) fn plan_playlist(
        &self,
        path: &str,
        folder: Option<String>,
        cf: Uuid,
        (parent, ancestors): (Uuid, Vec<Uuid>),
        ctx: &PlanCtx<'_>,
        out: &mut Vec<Planned>,
    ) {
        let is_file = folder.is_none();
        if !is_file {
            // Nothing below a playlist folder resolves: rows an older scan
            // planned there (an album and its tracks, say) are reconciled
            // away. The playlist itself is planned, so it is never stale.
            ctx.excluded.borrow_mut().push(path.to_owned());
        }
        let name = folder.unwrap_or_else(|| file_stem(path));
        let Some((id, mut entity)) =
            self.base_item(ctx, BaseItemKind::Playlist, cf, parent, name, path, true)
        else {
            return;
        };
        // `MediaType => PlaylistMediaType`: `Audio` for a playlist file; a
        // folder's is its `playlist.xml`'s (`PlaylistXmlParser`), else
        // `Unknown`, the enum's default.
        let media_type = if is_file {
            "Audio"
        } else {
            folder_media_type(path)
        };
        entity.media_type = Some(media_type.to_owned());
        entity.is_in_mixed_folder = is_file;
        entity.data = Some(
            serde_json::json!({
                "OwnerUserId": crate::item_data::json_guid(Uuid::nil()),
                "OpenAccess": true,
                "Shares": [],
                "PlaylistMediaType": media_type,
            })
            .to_string(),
        );
        ctx.emit(
            out,
            Planned {
                id,
                entity,
                ancestors,
                generated_names: Vec::new(),
            },
        );
    }

    /// Plans each playlist file among `entries` under `parent` — the file
    /// arm, for a caller in a music or untyped library.
    pub(super) fn plan_playlist_files(
        &self,
        entries: &[FileSystemEntryInfo],
        cf: Uuid,
        (parent, ancestors): (Uuid, &[Uuid]),
        ctx: &PlanCtx<'_>,
        out: &mut Vec<Planned>,
    ) {
        for entry in entries {
            if entry.type_ != FileSystemEntryType::Directory && is_playlist_file(&entry.path) {
                self.plan_playlist(
                    &entry.path,
                    None,
                    cf,
                    (parent, ancestors.to_vec()),
                    ctx,
                    out,
                );
            }
        }
    }

    /// Plans `dir` when it is a playlist folder, which the walk then leaves
    /// alone, and says whether it was. `holds_xml` answers from the caller's
    /// listing of `dir`, asked only when the name does not decide: a walk
    /// that lists `dir` next anyway takes it ahead ([`Self::prelist`]).
    pub(super) fn plan_playlist_folder(
        &self,
        dir: &str,
        holds_xml: impl FnOnce() -> bool,
        cf: Uuid,
        (parent, ancestors): (Uuid, Vec<Uuid>),
        ctx: &PlanCtx<'_>,
        out: &mut Vec<Planned>,
    ) -> bool {
        let Some(name) = playlist_folder_name(dir, holds_xml) else {
            return false;
        };
        // Nothing below a playlist folder is walked.
        ctx.prelisted.borrow_mut().remove(dir);
        self.plan_playlist(dir, Some(name), cf, (parent, ancestors), ctx, out);
        true
    }

    /// Runs the local reader of the playlist file `due`, or takes what its
    /// folder's `playlist.xml` gave, and writes the members and shares with
    /// its ownership row ([`sync_scanned_playlists`]), then its stamp. Then
    /// the folder's `playlist.xml` is written back: that refresh is a
    /// `MetadataImport`, which `PlaylistXmlSaver` writes, where the library
    /// lets it.
    ///
    /// The file is merged under the playlist's metadata lock, which
    /// every change of a playlist holds until its file is written. A playlist
    /// changed over the API since the file was read keeps that change: the
    /// file would undo it, and give a user whose share was taken away their
    /// access back.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure, which leaves the
    /// playlist unstamped, for the next scan to read again. So does a process
    /// that ends between the two writes, though the members are stored then.
    ///
    /// [`sync_scanned_playlists`]: ferrofin_traits::persistence::ItemPersistenceService::sync_scanned_playlists
    pub(super) async fn read_playlist(
        &self,
        due: DuePlaylist,
        folders: &[VirtualFolderInfo],
        edits: Option<&dyn PriorityLane>,
    ) -> Result<(), ServiceError> {
        let from_xml = due.xml.is_some();
        let _metadata = self.lock_playlist(due.id).await;
        if from_xml && edits.is_some_and(|lane| lane.edited_since(due.id, due.edit_mark)) {
            tracing::debug!(item_id = %due.id, "playlist changed during its refresh: its playlist.xml is left unread");
            if due.stamp.is_some() {
                self.persistence
                    .set_date_last_refreshed(due.id, due.stamp)
                    .await?;
            }
            return Ok(());
        }
        let (members, shares, from_file) = match due.xml {
            Some(xml) => (Some(xml.members), Some(xml.shares), false),
            None => off_runtime(|| {
                let members = read_members(&due.path, &member_roots(folders));
                (members, None, is_file_playlist(&due.path))
            }),
        };
        self.persistence
            .sync_scanned_playlists(&[ScannedPlaylist {
                id: due.id,
                members,
                from_file,
                replace: due.replace,
                shares,
            }])
            .await?;
        if due.stamp.is_some() {
            self.persistence
                .set_date_last_refreshed(due.id, due.stamp)
                .await?;
        }
        if from_xml {
            self.save_metadata_sidecars(
                due.id,
                ferrofin_traits::providers::ItemUpdateType::MetadataImport,
            )
            .await;
        }
        Ok(())
    }

    /// The metadata lock of `playlist`. An edit saves the whole row it read
    /// under it, so what is written to the row's `Data` waits for the edit.
    async fn lock_playlist(&self, playlist: Uuid) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let providers = self.metadata_savers.as_ref()?;
        Some(providers.lock_item_metadata(playlist).await)
    }

    /// Adds to the playlist `item`, whose readers are not due, the entries of
    /// its file that named nothing stored when it was read and do now, each at
    /// its place in the file ([`missing_entries`]). A playlist whose row
    /// (`stored`) keeps none costs nothing; the others cost one batch of path
    /// lookups, and one for each entry known by its id alone, and no file is
    /// opened: most of what is still missing never becomes an item. A locked
    /// playlist is left as it is, as by the readers. Whether any was added.
    ///
    /// The playlist is saved as of `scan_start`, before the scan looked at the
    /// file: a change made to it since is newer than that, and read by the next
    /// scan.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    pub(super) async fn add_missing_entries(
        &self,
        item: &Planned,
        stored: Option<&BaseItemEntity>,
        folders: &[VirtualFolderInfo],
        scan_start: DateTime<Utc>,
    ) -> Result<bool, ServiceError> {
        let Some(playlist) = item.entity.path.as_deref() else {
            return Ok(false);
        };
        if !stored.is_some_and(|row| missing_entries::any(row.data.as_deref())) {
            return Ok(false);
        }
        let from_file = is_file_playlist(playlist);
        let missing = self.persistence.missing_playlist_entries(item.id).await?;
        // The names a file's entry counts under; a `playlist.xml`'s is as
        // written (`FindByPath`).
        let names = |path: &str| {
            if from_file {
                missing_entries::forms(path)
            } else {
                vec![path.to_owned()]
            }
        };
        let paths: Vec<String> = missing
            .iter()
            .filter_map(|(_, entry)| entry.path.as_deref())
            .flat_map(names)
            .collect();
        let rows = self.persistence.items_at_paths(&paths).await?;
        let stored: std::collections::HashSet<String> = rows
            .into_iter()
            .flatten()
            .filter_map(|row| row.path)
            .collect();
        let roots = member_roots(folders);
        let found: Vec<(PlaylistMember, Option<String>)> = missing
            .into_iter()
            .filter_map(|(_, entry)| {
                let path = entry
                    .path
                    .as_deref()
                    .filter(|path| names(path).iter().any(|name| stored.contains(name)))
                    .and_then(|path| {
                        if from_file {
                            off_runtime(|| member_path(path, &roots))
                        } else {
                            Some(path.to_owned())
                        }
                    });
                (path.is_some() || entry.item_id.is_some()).then_some((entry, path))
            })
            .collect();
        if found.is_empty() {
            return Ok(false);
        }
        let _metadata = self.lock_playlist(item.id).await;
        self.persistence
            .add_missing_playlist_entries(item.id, &found, scan_start)
            .await
    }

    /// Whether `run` leaves the playlist `item`, whose readers are due, as it
    /// is, since it names something not stored that is still to come: from
    /// the rest of the scan serving `run`, which then refreshes the playlist
    /// itself ([`ScanRun::late`]), or, in a walk that left a folder
    /// `unfinished`, from the next scan. It loses its stamp, so the next scan
    /// reads it whatever becomes of this one. A playlist whose names cannot
    /// be looked up is left too.
    pub(super) async fn leaves_playlist(
        &self,
        item: &Planned,
        entity: &BaseItemEntity,
        folders: &[VirtualFolderInfo],
        run: ScanRun<'_>,
        unfinished: bool,
    ) -> bool {
        let late = run
            .late
            .filter(|late| run.touched.is_some() && lock_late(late).is_some());
        let Some(path) = item.entity.path.clone() else {
            return false;
        };
        if late.is_none() && !unfinished {
            return false;
        }
        match self.names_unstored(&path, entity, folders).await {
            Ok(false) => return false,
            Ok(true) => {
                tracing::debug!(item_id = %item.id, "playlist names an item not stored yet");
            }
            Err(err) => {
                tracing::warn!(%err, item_id = %item.id, "could not look up what a playlist names");
            }
        }
        if let Err(err) = self
            .persistence
            .set_date_last_refreshed(item.id, None)
            .await
        {
            tracing::warn!(%err, item_id = %item.id, "could not mark a playlist to be read again");
        }
        if let Some(late) = late
            && let Some(late) = &mut *lock_late(late)
        {
            late.push(LaneRefresh {
                target: ScanTarget::Items(vec![path]),
                options: run.options.clone(),
                ancestors: run.ancestors.clone(),
                passes: ScanPasses::Touched,
                cancel: run.cancel.clone(),
                key: 0,
            });
        }
        true
    }

    /// Whether the playlist at `path` has an entry no stored item answers to
    /// (the lookup of [`sync_scanned_playlists`], by path, else by id) but one
    /// may yet: a file on disk, or an id alone.
    ///
    /// [`sync_scanned_playlists`]: ferrofin_traits::persistence::ItemPersistenceService::sync_scanned_playlists
    async fn names_unstored(
        &self,
        path: &str,
        entity: &BaseItemEntity,
        folders: &[VirtualFolderInfo],
    ) -> Result<bool, ServiceError> {
        let mut members =
            off_runtime(|| read_members(path, &member_roots(folders))).unwrap_or_default();
        if let Some(xml) = read_folder_xml(&mut entity.clone()).await {
            members.extend(xml.playlist.map_or_default(|xml| xml.members));
        }
        let paths: Vec<String> = members.iter().filter_map(|m| m.path.clone()).collect();
        // A store that cannot answer has nothing to come.
        let Some(stored) = self.persistence.items_at_paths(&paths).await? else {
            return Ok(false);
        };
        let stored: std::collections::HashSet<String> =
            stored.into_iter().filter_map(|row| row.path).collect();
        for PlaylistMember { path, item_id, .. } in members.into_iter().filter(|m| !m.not_found) {
            let to_come = match &path {
                Some(path) => !stored.contains(path) && off_runtime(|| Path::new(path).exists()),
                None => item_id.is_some(),
            };
            if to_come
                && match item_id {
                    Some(id) => !self.persistence.item_exists(id).await?,
                    None => true,
                }
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> FileSystemEntryInfo {
        FileSystemEntryInfo {
            name: entry_name(path).to_owned(),
            path: path.to_owned(),
            type_: FileSystemEntryType::File,
        }
    }

    /// `PlaylistResolver`'s directory arm: the marker anywhere in the name,
    /// any case, cut out and trimmed; else a `playlist.xml` among the files.
    #[rstest::rstest]
    #[case::marker("/m/Road Trip [playlist]", &[], Some("Road Trip"))]
    #[case::marker_any_case("/m/[PlayList] Road Trip/", &[], Some("Road Trip"))]
    #[case::marker_twice("/m/A [playlist] B [playlist]", &[], Some("A  B"))]
    #[case::marker_one_pass("/m/[play[playlist]list]", &[], Some("[playlist]"))]
    #[case::marker_alone("/m/[playlist]", &[], Some("[playlist]"))]
    #[case::xml("/m/Mix", &["/m/Mix/playlist.xml"], Some("Mix"))]
    #[case::xml_suffix("/m/Mix", &["/m/Mix/MyPlaylist.XML"], Some("Mix"))]
    #[case::plain("/m/Album", &["/m/Album/01.flac"], None)]
    fn the_directory_arm(#[case] dir: &str, #[case] files: &[&str], #[case] name: Option<&str>) {
        let entries: Vec<_> = files.iter().map(|f| file(f)).collect();
        assert_eq!(
            playlist_folder_name(dir, || holds_playlist_xml(&entries)).as_deref(),
            name
        );
    }

    #[test]
    fn a_playlist_xml_folder_must_hold_it_as_a_file() {
        let dir = FileSystemEntryInfo {
            type_: FileSystemEntryType::Directory,
            ..file("/m/Mix/playlist.xml")
        };
        assert!(!holds_playlist_xml(&[dir]));
    }

    /// A playlist file's own `<stem>.xml` sidecar is no `playlist.xml`: the
    /// album folder holding `playlist.m3u` stays an album.
    #[rstest::rstest]
    #[case::sidecar_of_playlist_m3u(&["/m/A/playlist.m3u", "/m/A/playlist.xml"], false)]
    #[case::sidecar_any_case(&["/m/A/Road Trip Playlist.M3U", "/m/A/Road Trip Playlist.xml"], false)]
    #[case::xml_without_its_file(&["/m/A/Road Trip Playlist.xml"], true)]
    #[case::folder_xml_beside_another_file(&["/m/A/mix.m3u", "/m/A/playlist.xml"], true)]
    fn a_playlist_files_sidecar_is_no_playlist_xml(#[case] files: &[&str], #[case] holds: bool) {
        let entries: Vec<_> = files.iter().map(|f| file(f)).collect();
        assert_eq!(holds_playlist_xml(&entries), holds);
    }

    #[test]
    fn a_marked_name_needs_no_listing() {
        let name = playlist_folder_name("/m/Mix [playlist]", || panic!("listed"));
        assert_eq!(name.as_deref(), Some("Mix"));
    }

    /// `shouldReplace`: a Default scan and any replace-all refresh replace
    /// the members; a full refresh that keeps metadata, and a validation,
    /// merge the stored ones after.
    #[rstest::rstest]
    #[case(MetadataRefreshMode::Default, false, true)]
    #[case(MetadataRefreshMode::FullRefresh, true, true)]
    #[case(MetadataRefreshMode::Default, true, true)]
    #[case(MetadataRefreshMode::FullRefresh, false, false)]
    #[case(MetadataRefreshMode::ValidationOnly, false, false)]
    #[case(MetadataRefreshMode::ValidationOnly, true, false)]
    fn members_replace_as_should_replace_says(
        #[case] mode: MetadataRefreshMode,
        #[case] replace_all: bool,
        #[case] replaces: bool,
    ) {
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: mode,
            replace_all_metadata: replace_all,
            ..MetadataRefreshOptions::default()
        };
        assert_eq!(replaces_members(&options), replaces);
    }

    #[test]
    fn entries_resolve_on_disk_under_a_library_and_in_either_normal_form() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_string_lossy().into_owned();
        // Stored decomposed, as macOS writes it; listed composed.
        let nfd: String = format!("{root}/Cafe\u{301}.mp3");
        std::fs::write(&nfd, b"").expect("write");
        let nfc = format!("{root}/Caf\u{e9}.mp3");
        let roots = vec![root.to_uppercase()];
        assert_eq!(member_path(&nfc, &roots), Some(nfd.clone()));
        assert_eq!(member_path(&nfd, &roots), Some(nfd.clone()));
        assert_eq!(member_path(&format!("{root}/missing.mp3"), &roots), None);
        assert_eq!(member_path(&nfd, &["/elsewhere".to_owned()]), None);
    }

    #[test]
    fn a_file_playlist_reads_its_entries_and_never_its_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_string_lossy().into_owned();
        let track = format!("{root}/a.mp3");
        std::fs::write(&track, b"").expect("write");
        let m3u = format!("{root}/Mix.m3u");
        std::fs::write(&m3u, "a.mp3\nmissing.mp3\na.mp3\n").expect("write");
        // The sidecar Jellyfin writes beside it, with no members.
        std::fs::write(
            format!("{root}/Mix.xml"),
            "<?xml version=\"1.0\"?><Item><LocalTitle>Mix</LocalTitle></Item>",
        )
        .expect("write");
        let roots = vec![root];
        let member = |path: String, not_found| PlaylistMember {
            item_id: None,
            path: Some(path),
            not_found,
        };
        let missing = member(format!("{}/missing.mp3", roots[0]), true);
        assert_eq!(
            read_members(&m3u, &roots),
            Some(vec![
                member(track.clone(), false),
                missing.clone(),
                member(track.clone(), false)
            ])
        );
        // A file outside every library names nothing either.
        std::fs::write(&m3u, "a.mp3\nmissing.mp3\n").expect("write");
        assert_eq!(
            read_members(&m3u, &[]),
            Some(vec![member(track, true), missing])
        );
    }

    /// `PlaylistXmlProvider` in the scan: the whole `BaseItemXmlParser` set.
    /// A title that is not blank names the playlist, other values fill what
    /// the row lacks, and the members, shares and lock wait for the merge.
    #[tokio::test]
    async fn a_playlist_folder_reads_its_playlist_xml() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("Road Trip [playlist]");
        std::fs::create_dir(&folder).expect("mkdir");
        let folder = folder.to_string_lossy().into_owned();
        let planned = || BaseItemEntity {
            type_: "MediaBrowser.Controller.Playlists.Playlist".into(),
            path: Some(folder.clone()),
            name: Some("Road Trip".into()),
            ..Default::default()
        };
        // No `playlist.xml`: nothing to say.
        let mut row = planned();
        assert!(read_folder_xml(&mut row).await.is_none());
        assert_eq!(row, planned());
        let (id, user) = (Uuid::new_v4(), Uuid::new_v4());
        std::fs::write(
            format!("{folder}/playlist.xml"),
            format!(
                "<?xml version=\"1.0\"?><Item><LocalTitle> Summer Mix </LocalTitle>\
                 <Overview>Songs for the road</Overview><LockData>true</LockData>\
                 <LockedFields>Name|Genres</LockedFields><Genres><Genre>Pop</Genre></Genres>\
                 <PlaylistItems>\
                 <PlaylistItem><Path>/m/a.mp3</Path></PlaylistItem>\
                 <PlaylistItem><ItemId>{}</ItemId></PlaylistItem>\
                 </PlaylistItems><Shares><Share><UserId>{user}</UserId>\
                 <CanEdit>true</CanEdit></Share></Shares></Item>",
                id.simple()
            ),
        )
        .expect("write");
        let mut row = planned();
        let local = read_folder_xml(&mut row).await.expect("read");
        assert_eq!(row.name.as_deref(), Some("Summer Mix"));
        assert_eq!(row.overview.as_deref(), Some("Songs for the road"));
        assert_eq!(row.genres.as_deref(), Some("Pop"));
        assert!(row.is_locked && local.found && local.is_locked);
        assert_eq!(
            local.locked_fields,
            vec![
                ferrofin_model::entities::MetadataField::Name,
                ferrofin_model::entities::MetadataField::Genres
            ]
        );
        let xml = local.playlist.expect("playlist parts");
        assert!(xml.locked);
        assert_eq!(xml.shares, vec![PlaylistUserPermissions::new(user, true)]);
        assert_eq!(
            xml.members,
            vec![
                PlaylistMember {
                    path: Some("/m/a.mp3".to_owned()),
                    ..PlaylistMember::default()
                },
                PlaylistMember {
                    item_id: Some(id),
                    ..PlaylistMember::default()
                },
            ]
        );
        // A blank title keeps the folder's name; the folder's members are
        // no file's entries.
        std::fs::write(
            format!("{folder}/playlist.xml"),
            "<Item><LocalTitle>  </LocalTitle></Item>",
        )
        .expect("write");
        let mut row = planned();
        let local = read_folder_xml(&mut row).await.expect("read");
        assert_eq!(row.name.as_deref(), Some("Road Trip"));
        let xml = local.playlist.expect("playlist parts");
        assert!(xml.members.is_empty() && xml.shares.is_empty() && !xml.locked);
        assert_eq!(read_members(&folder, &[]), None);
    }
}
