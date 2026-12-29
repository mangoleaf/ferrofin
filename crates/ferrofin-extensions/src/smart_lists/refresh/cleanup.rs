// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `CleanupTask`: the weekly sweep of what deleted lists leave behind —
//! list folders without a `config.json`, Jellyfin playlists and box sets
//! tethered to a list that is gone or disabled (and the stored ids that
//! named them), and the empty legacy `images` folder.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::DayOfWeek;
use ferrofin_model::tasks::{TaskTriggerInfo, TaskTriggerInfoType};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::smart_lists::{SmartPlaylistStore, TetheredContainer};
use ferrofin_traits::tasks::{ScheduledTask, TaskProgress};
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use uuid::Uuid;

use super::super::EXTENSION_ID;
use super::super::model::{SmartCollectionDto, SmartPlaylistDto};
use super::super::store::{SmartListStore, StoreRead};

/// Files a folder may hold and still be empty (`FileSystemHelper.SystemFiles`).
const SYSTEM_FILES: &[&str] = &[".DS_Store", "Thumbs.db", "desktop.ini"];

/// How young a tethered item is left alone: Jellyfin may store
/// `DateCreated` as local wall-clock time, 12 hours behind to 14 ahead of
/// UTC, and the race the margin covers spans seconds.
const RECENCY_MARGIN: TimeDelta = TimeDelta::hours(40);

const TICKS_PER_HOUR: i64 = 36_000_000_000;

/// The kind-aware exemptions (`BuildTetherExemptions`): the enabled
/// collections, and each enabled playlist's users.
#[derive(Debug, Default)]
pub struct TetherExemptions {
    /// Enabled collection ids, lower-cased.
    pub collections: HashSet<String>,
    /// Enabled playlist ids, lower-cased, with their users.
    pub playlist_users: HashMap<String, HashSet<Uuid>>,
}

/// `BuildTetherExemptions`.
#[must_use]
pub fn build_tether_exemptions(
    playlists: &[SmartPlaylistDto],
    collections: &[SmartCollectionDto],
) -> TetherExemptions {
    let mut exemptions = TetherExemptions::default();
    for collection in collections {
        if let Some(id) = collection.common.id.as_deref().filter(|i| !i.is_empty())
            && collection.common.enabled
        {
            exemptions.collections.insert(id.to_lowercase());
        }
    }
    for playlist in playlists {
        let Some(id) = playlist.common.id.as_deref().filter(|i| !i.is_empty()) else {
            continue;
        };
        if !playlist.common.enabled {
            continue;
        }
        let mut users: HashSet<Uuid> = playlist
            .user_playlists
            .iter()
            .flatten()
            .filter_map(|m| parse_dotnet_guid(&m.user_id))
            .collect();
        if let Some(legacy) = playlist
            .common
            .user_id
            .as_deref()
            .filter(|u| !u.is_empty())
            .and_then(parse_dotnet_guid)
        {
            users.insert(legacy);
        }
        exemptions.playlist_users.insert(id.to_lowercase(), users);
    }
    exemptions
}

/// `IsOrphanedTetheredItem`: a playlist is kept only while its list is
/// enabled and its owner still one of the list's users; a box set while its
/// list is enabled.
#[must_use]
pub fn is_orphaned_tethered_item(item: &TetheredContainer, exemptions: &TetherExemptions) -> bool {
    if item.smart_list_id.is_empty() {
        return false;
    }
    let tether = item.smart_list_id.to_lowercase();
    match item.kind {
        BaseItemKind::Playlist => !exemptions.playlist_users.get(&tether).is_some_and(|users| {
            // `OwnerUserId` is the empty GUID when unset.
            users.contains(&item.owner_user_id.unwrap_or_else(Uuid::nil))
        }),
        BaseItemKind::BoxSet => !exemptions.collections.contains(&tether),
        _ => false,
    }
}

/// `FileSystemHelper.IsDirectoryEffectivelyEmpty`: no folders, and no files
/// but system files.
fn is_directory_effectively_empty(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else {
        return !path.exists();
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if file_type.is_dir() {
            return false;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !SYSTEM_FILES.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
            return false;
        }
    }
    true
}

/// `CleanupTask`.
pub struct CleanupTask {
    store: Arc<SmartListStore>,
    containers: Arc<dyn SmartPlaylistStore>,
    plugins: Arc<dyn PluginManager>,
}

impl CleanupTask {
    /// The task over the list store, the tethered containers and the
    /// plugin's enabled flag.
    #[must_use]
    pub fn new(
        store: Arc<SmartListStore>,
        containers: Arc<dyn SmartPlaylistStore>,
        plugins: Arc<dyn PluginManager>,
    ) -> Self {
        Self {
            store,
            containers,
            plugins,
        }
    }

    /// `ExecuteAsync` at `now`.
    ///
    /// # Errors
    /// The tethered items could not be read.
    pub async fn run(
        &self,
        progress: &TaskProgress,
        now: DateTime<Utc>,
    ) -> Result<(), ServiceError> {
        tracing::info!("SmartLists: starting cleanup task");
        // One snapshot for both phases, so they agree on what exists.
        let read = self.store.read_all();
        // The folder phase owns 0-80 % of the progress.
        if !self.cleanup_orphaned_folders(progress) {
            return Ok(());
        }
        if progress.stop_requested() {
            return Ok(());
        }
        if let Err(error) = self
            .cleanup_orphaned_tethered_items(read, progress, now)
            .await
        {
            tracing::error!(%error, "SmartLists: error during cleanup task");
            return Err(error);
        }
        self.cleanup_legacy_images_folder();
        progress.report(100.0);
        tracing::info!("SmartLists: cleanup task completed");
        Ok(())
    }

    /// `CleanupOrphanedFoldersAsync`: removes each GUID folder without a
    /// `config.json` (never `backups`). A folder whose `config.json` exists
    /// is never an orphan here. Returns `false` when stopped.
    fn cleanup_orphaned_folders(&self, progress: &TaskProgress) -> bool {
        let base = self.store.file_system().base_path();
        let Ok(entries) = fs::read_dir(base) else {
            progress.report(80.0);
            return true;
        };
        let folders: Vec<_> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .filter(|path| {
                let name = path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                // `backups` is the backup task's.
                !name.eq_ignore_ascii_case("backups") && parse_dotnet_guid(&name).is_some()
            })
            .collect();
        tracing::debug!(count = folders.len(), "SmartLists: GUID folders to check");
        if folders.is_empty() {
            progress.report(80.0);
            tracing::info!("SmartLists: no folders to clean up");
            return true;
        }
        let mut orphaned = 0;
        for (index, folder) in folders.iter().enumerate() {
            if progress.stop_requested() {
                return false;
            }
            if !folder.join("config.json").exists() {
                tracing::debug!(path = %folder.display(), "SmartLists: cleaning up orphaned folder");
                match fs::remove_dir_all(folder) {
                    Ok(()) => orphaned += 1,
                    Err(error) => {
                        tracing::warn!(path = %folder.display(), %error, "SmartLists: failed to delete orphaned folder");
                    }
                }
            }
            #[allow(clippy::cast_precision_loss)]
            progress.report((index + 1) as f64 / folders.len() as f64 * 80.0);
        }
        tracing::info!(
            checked = folders.len(),
            removed = orphaned,
            "SmartLists: folder cleanup completed"
        );
        true
    }

    /// `CleanupOrphanedTetheredItemsAsync`: deletes the playlists and box
    /// sets tethered to a list that is gone or disabled. A partial store
    /// read stops the sweep: a file that failed to parse cannot be told
    /// from a deleted list.
    async fn cleanup_orphaned_tethered_items(
        &self,
        read: StoreRead,
        progress: &TaskProgress,
        now: DateTime<Utc>,
    ) -> Result<(), ServiceError> {
        let recency_threshold = now - RECENCY_MARGIN;
        if read.skipped_files > 0 {
            tracing::warn!(
                skipped_files = read.skipped_files,
                "SmartLists: skipping tethered item cleanup, smart list files failed to load; cannot safely distinguish deleted lists"
            );
            return Ok(());
        }
        let exemptions = build_tether_exemptions(&read.playlists, &read.collections);
        let candidates: Vec<TetheredContainer> = self
            .containers
            .tethered_containers()
            .await?
            .into_iter()
            .filter(|item| is_orphaned_tethered_item(item, &exemptions))
            .collect();
        if candidates.is_empty() {
            tracing::debug!("SmartLists: no orphaned tethered Jellyfin items found");
            return Ok(());
        }
        // Read again just before deleting: a save or enable since the first
        // read must not be taken for a deletion.
        let fresh = self.store.read_all();
        if fresh.skipped_files > 0 {
            tracing::warn!(
                skipped_files = fresh.skipped_files,
                "SmartLists: aborting tethered item cleanup, smart list files failed to load on re-read; cannot safely distinguish deleted lists"
            );
            return Ok(());
        }
        let fresh_exemptions = build_tether_exemptions(&fresh.playlists, &fresh.collections);
        let mut orphans = Vec::new();
        let mut skipped_recent = 0;
        let mut re_exempted = 0;
        for candidate in candidates {
            // `DateTime.MinValue` when unknown, which is never recent.
            if candidate
                .date_created
                .is_some_and(|created| created >= recency_threshold)
            {
                skipped_recent += 1;
                continue;
            }
            if !is_orphaned_tethered_item(&candidate, &fresh_exemptions) {
                re_exempted += 1;
                continue;
            }
            orphans.push(candidate);
        }
        if orphans.is_empty() {
            tracing::debug!(
                "SmartLists: no orphaned tethered Jellyfin items remained after re-check"
            );
            return Ok(());
        }
        let mut deleted: HashSet<Uuid> = HashSet::new();
        for orphan in &orphans {
            if progress.stop_requested() {
                return Ok(());
            }
            tracing::warn!(
                kind = ?orphan.kind,
                name = %orphan.name,
                item_id = %orphan.id,
                smart_list_id = %orphan.smart_list_id,
                "SmartLists: deleting orphaned item tethered to a missing or disabled smart list"
            );
            match self.containers.delete_tethered_container(orphan.id).await {
                Ok(()) => {
                    deleted.insert(orphan.id);
                }
                Err(error) => {
                    tracing::warn!(name = %orphan.name, item_id = %orphan.id, %error, "SmartLists: failed to delete orphaned tethered item, continuing");
                }
            }
        }
        if !deleted.is_empty() {
            self.clear_dangling_stored_ids(&fresh.playlists, &fresh.collections, &deleted);
        }
        tracing::info!(
            deleted = deleted.len(),
            orphans = orphans.len(),
            "SmartLists: tethered item cleanup completed"
        );
        if skipped_recent > 0 || re_exempted > 0 {
            tracing::debug!(
                skipped_recent,
                re_exempted,
                "SmartLists: tethered item cleanup skipped recently created items and re-exempted items on re-check"
            );
        }
        Ok(())
    }

    /// `ClearDanglingStoredIdsAsync`: clears every stored id naming a
    /// deleted item, each list reloaded just before it is saved. A failed
    /// save is logged; the id then stays until the list is next saved.
    fn clear_dangling_stored_ids(
        &self,
        playlists: &[SmartPlaylistDto],
        collections: &[SmartCollectionDto],
        deleted: &HashSet<Uuid>,
    ) {
        let names_deleted = |id: Option<&str>| {
            id.filter(|i| !i.is_empty())
                .and_then(parse_dotnet_guid)
                .is_some_and(|i| deleted.contains(&i))
        };
        for snapshot in playlists {
            let dangling = snapshot
                .user_playlists
                .iter()
                .flatten()
                .any(|m| names_deleted(m.jellyfin_playlist_id.as_deref()))
                || names_deleted(snapshot.jellyfin_playlist_id.as_deref());
            if !dangling {
                continue;
            }
            let Some(guid) = snapshot.common.id.as_deref().and_then(parse_dotnet_guid) else {
                tracing::debug!(smart_list_id = ?snapshot.common.id, "SmartLists: skipping dangling ID clear, the list has an unparsable ID");
                continue;
            };
            let Some(mut playlist) = self.store.get_playlist(guid) else {
                tracing::debug!(smart_list_id = %guid, "SmartLists: skipping dangling ID clear, the list was deleted meanwhile");
                continue;
            };
            let mut mutated = false;
            for mapping in playlist.user_playlists.iter_mut().flatten() {
                if names_deleted(mapping.jellyfin_playlist_id.as_deref()) {
                    tracing::debug!(user_id = %mapping.user_id, smart_list_id = %guid, "SmartLists: clearing dangling JellyfinPlaylistId");
                    mapping.jellyfin_playlist_id = None;
                    mutated = true;
                }
            }
            if names_deleted(playlist.jellyfin_playlist_id.as_deref()) {
                tracing::debug!(smart_list_id = %guid, "SmartLists: clearing dangling legacy JellyfinPlaylistId");
                playlist.jellyfin_playlist_id = None;
                mutated = true;
            }
            if mutated && let Err(error) = self.store.save_playlist(playlist) {
                tracing::warn!(smart_list_id = %guid, %error, "SmartLists: failed to clear dangling stored playlist ID(s)");
            }
        }
        for snapshot in collections {
            if !names_deleted(snapshot.jellyfin_collection_id.as_deref()) {
                continue;
            }
            let Some(guid) = snapshot.common.id.as_deref().and_then(parse_dotnet_guid) else {
                tracing::debug!(smart_list_id = ?snapshot.common.id, "SmartLists: skipping dangling ID clear, the list has an unparsable ID");
                continue;
            };
            let Some(mut collection) = self.store.get_collection(guid) else {
                tracing::debug!(smart_list_id = %guid, "SmartLists: skipping dangling ID clear, the list was deleted meanwhile");
                continue;
            };
            if !names_deleted(collection.jellyfin_collection_id.as_deref()) {
                continue;
            }
            tracing::debug!(smart_list_id = %guid, "SmartLists: clearing dangling JellyfinCollectionId");
            collection.jellyfin_collection_id = None;
            if let Err(error) = self.store.save_collection(collection) {
                tracing::warn!(smart_list_id = %guid, %error, "SmartLists: failed to clear dangling stored collection ID");
            }
        }
    }

    /// `CleanupLegacyImagesFolder`: the empty folders of `images`, then
    /// `images` itself once empty.
    fn cleanup_legacy_images_folder(&self) {
        let legacy = self.store.file_system().base_path().join("images");
        if !legacy.is_dir() {
            return;
        }
        let result = (|| -> std::io::Result<()> {
            for entry in fs::read_dir(&legacy)?.flatten() {
                let path = entry.path();
                if entry.file_type()?.is_dir() && is_directory_effectively_empty(&path) {
                    fs::remove_dir_all(&path)?;
                    tracing::debug!(path = %path.display(), "SmartLists: deleted empty legacy image folder");
                }
            }
            if is_directory_effectively_empty(&legacy) {
                fs::remove_dir_all(&legacy)?;
                tracing::info!(path = %legacy.display(), "SmartLists: deleted empty legacy images folder");
            }
            Ok(())
        })();
        if let Err(error) = result {
            tracing::warn!(path = %legacy.display(), %error, "SmartLists: failed to clean up legacy images folder");
        }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for CleanupTask {
    fn key(&self) -> &str {
        "SmartListsCleanup"
    }

    fn name(&self) -> &str {
        "SmartLists cleanup task"
    }

    fn description(&self) -> &str {
        "Cleans up orphaned data from SmartLists, including custom images from deleted lists and leftover Jellyfin playlists/collections from deleted or disabled smart lists."
    }

    fn category(&self) -> &str {
        "SmartLists"
    }

    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        // Weekly, on Sunday at 04:00.
        vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::WeeklyTrigger,
            day_of_week: Some(DayOfWeek::Sunday),
            time_of_day_ticks: Some(4 * TICKS_PER_HOUR),
            ..TaskTriggerInfo::default()
        }]
    }

    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // A disabled plugin is not loaded upstream, so its task never runs.
        let enabled = matches!(
            self.plugins.get_plugin(EXTENSION_ID).await,
            Ok(Some(p)) if p.enabled
        );
        if !enabled {
            tracing::debug!("SmartLists disabled; skipping the cleanup task");
            return Ok(());
        }
        self.run(progress, Utc::now()).await
    }
}

#[cfg(test)]
mod tests;
