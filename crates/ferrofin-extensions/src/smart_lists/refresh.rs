// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Refreshing lists: the queue every refresh goes through
//! (`RefreshQueueService`), its status (`RefreshStatusService`), the manual
//! refreshes (`ManualRefreshService`), the automatic and scheduled ones
//! (`AutoRefreshService`) and the weekly cleanup (`CleanupTask`).

pub mod auto;
pub mod cleanup;
pub mod manual;
pub mod queue;
pub mod schedule;
pub mod status;

use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::UserDataManager;
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::smart_lists::SmartListCatalog;
use ferrofin_util::guid_extensions::parse_dotnet_guid;

use super::collections::CollectionRefresher;
use super::model::{SmartCollectionDto, SmartListDto, SmartListType, SmartPlaylistDto};
use super::playlists::PlaylistRefresher;
use super::store::SmartListStore;
use crate::ExtensionContext;
use auto::{AutoRefreshService, AutoRefreshUserDataListener, ListRemover, ListRemovers};
use queue::{Drain, QueueWorker, RefreshQueue, RefreshQueueItem};
use status::RefreshStatusService;

/// `RefreshQueueService.ProcessRefreshAsync`: each entry's list reloaded
/// from the store before it is built.
pub struct ListWorker {
    store: Arc<SmartListStore>,
    playlists: Arc<PlaylistRefresher>,
    collections: Arc<CollectionRefresher>,
}

impl ListWorker {
    /// The worker refreshing playlists through `playlists` and collections
    /// through `collections`.
    #[must_use]
    pub fn new(
        store: Arc<SmartListStore>,
        playlists: Arc<PlaylistRefresher>,
        collections: Arc<CollectionRefresher>,
    ) -> Self {
        Self {
            store,
            playlists,
            collections,
        }
    }
}

/// What the queue builds an entry from.
#[derive(Debug)]
pub enum Reloaded<T> {
    /// The list as stored now.
    Stored(T),
    /// Its file is unreadable: the copy queued with the entry.
    Queued(T),
    /// It was deleted after it was queued.
    Deleted,
}

/// The reload of `ProcessRefreshAsync`: a list deleted since it was queued
/// is not resurrected from the queued copy; one whose file cannot be read
/// is built from that copy. A list id that is not a GUID is never reloaded.
pub fn reload<T>(
    store: &SmartListStore,
    item: &RefreshQueueItem,
    queued: T,
    get: impl FnOnce(uuid::Uuid) -> Option<T>,
) -> Reloaded<T> {
    let Some(guid) = parse_dotnet_guid(&item.list_id) else {
        return Reloaded::Queued(queued);
    };
    if let Some(latest) = get(guid) {
        return Reloaded::Stored(latest);
    }
    if store.file_system().file_path(&item.list_id).is_none() {
        tracing::info!(operation = ?item.operation, list = %item.list_name, list_id = %item.list_id, "SmartLists: skipping operation, the list no longer exists in the store");
        return Reloaded::Deleted;
    }
    tracing::warn!(list = %item.list_name, list_id = %item.list_id, "SmartLists: could not load the list from its config file; refreshing from the copy captured when the operation was queued");
    Reloaded::Queued(queued)
}

#[async_trait]
impl QueueWorker for ListWorker {
    async fn process(
        &self,
        item: &RefreshQueueItem,
        drain: &mut Drain,
        status: &Arc<RefreshStatusService>,
    ) -> Result<(), ServiceError> {
        let list_id = item.list_id.clone();
        let status = Arc::clone(status);
        let progress = move |processed: usize, total: usize| {
            status.update_progress(
                &list_id,
                i32::try_from(processed).unwrap_or(i32::MAX),
                i32::try_from(total).unwrap_or(i32::MAX),
            );
        };
        match (&item.list_data, item.list_type) {
            (SmartListDto::Playlist(queued), SmartListType::Playlist) => {
                let playlist: SmartPlaylistDto =
                    match reload(&self.store, item, queued.clone(), |id| {
                        self.store.get_playlist(id)
                    }) {
                        Reloaded::Stored(p) | Reloaded::Queued(p) => p,
                        Reloaded::Deleted => return Ok(()),
                    };
                self.playlists
                    .refresh_in_drain(
                        playlist,
                        item.triggering_user_ids.as_deref(),
                        drain,
                        Some(&progress),
                    )
                    .await
            }
            (SmartListDto::Collection(queued), SmartListType::Collection) => {
                let collection: SmartCollectionDto =
                    match reload(&self.store, item, queued.clone(), |id| {
                        self.store.get_collection(id)
                    }) {
                        Reloaded::Stored(c) | Reloaded::Queued(c) => c,
                        Reloaded::Deleted => return Ok(()),
                    };
                self.collections
                    .refresh_in_drain(collection, drain, Some(&progress))
                    .await
            }
            // Upstream casts `ListData` to the entry's type, and throws when they differ.
            _ => Err(ServiceError::backend(format!(
                "ListData of list {} is not a {}",
                item.list_id, item.list_type
            ))),
        }
    }
}

/// The refresh services one server runs: the status, the queue and
/// auto-refresh, sharing the list store.
pub struct RefreshRuntime {
    /// `RefreshStatusService`.
    pub status: Arc<RefreshStatusService>,
    /// `RefreshQueueService`.
    pub queue: Arc<RefreshQueue>,
    /// `AutoRefreshService`.
    pub auto: Arc<AutoRefreshService>,
    /// Auto-refresh's `UserDataSaved` handler. The user-data manager holds
    /// it weakly; this keeps it alive.
    pub user_data_listener: Arc<AutoRefreshUserDataListener>,
}

impl RefreshRuntime {
    /// The services over `store`, refreshing through `worker`, removing
    /// Jellyfin lists through `remover`, reading changed items from `catalog`
    /// and saved user data from `user_data`, and gated on the plugin's
    /// enabled flag in `plugins`. Nothing runs until [`Self::start`].
    #[must_use]
    pub fn new(
        store: &Arc<SmartListStore>,
        worker: Arc<dyn QueueWorker>,
        remover: Arc<dyn ListRemover>,
        catalog: Arc<dyn SmartListCatalog>,
        user_data: Arc<dyn UserDataManager>,
        plugins: Arc<dyn PluginManager>,
    ) -> Self {
        let status = Arc::new(RefreshStatusService::new());
        let queue = Arc::new(RefreshQueue::new(Arc::clone(&status), worker));
        let auto = Arc::new(AutoRefreshService::new(
            Arc::clone(store),
            Arc::clone(&queue),
            catalog,
            user_data,
            plugins,
            remover,
        ));
        let user_data_listener = Arc::new(AutoRefreshUserDataListener::new(&auto));
        Self {
            status,
            queue,
            auto,
            user_data_listener,
        }
    }

    /// The services over the context's seams, refreshing playlists with
    /// `playlists` and collections with `collections`.
    #[must_use]
    pub fn from_context(
        cx: &ExtensionContext,
        store: &Arc<SmartListStore>,
        playlists: &Arc<PlaylistRefresher>,
        collections: &Arc<CollectionRefresher>,
    ) -> Self {
        Self::new(
            store,
            Arc::new(ListWorker::new(
                Arc::clone(store),
                Arc::clone(playlists),
                Arc::clone(collections),
            )),
            Arc::new(ListRemovers {
                playlists: Arc::clone(playlists),
                collections: Arc::clone(collections),
            }),
            Arc::clone(&cx.smart_list_catalog),
            Arc::clone(&cx.user_data),
            Arc::clone(&cx.plugins),
        )
    }

    /// Starts the queue's consumer and auto-refresh's timers.
    ///
    /// # Errors
    /// There is no runtime to run them on.
    pub fn start(&self) -> Result<(), ServiceError> {
        self.queue.start()?;
        self.auto.start()
    }
}

#[cfg(test)]
pub(crate) mod tests;
