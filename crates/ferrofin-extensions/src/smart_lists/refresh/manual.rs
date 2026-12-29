// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The manual refreshes (`Services/Shared/ManualRefreshService.cs`): the
//! refresh routes queue lists and answer at once; the queue refreshes them
//! in the background.

use std::time::Instant;

use super::super::model::{RefreshTriggerType, SmartListDto, SmartListType};
use super::super::service::RefreshOperation;
use super::super::store::SmartListStore;
use super::queue::{RefreshQueue, RefreshQueueItem};

/// What a refresh-all came to (`RefreshResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshResult {
    /// Whether every list was queued.
    pub success: bool,
    /// The message the route answers with.
    pub notification_message: String,
    /// The message logged.
    pub log_message: String,
    /// The lists queued.
    pub success_count: usize,
    /// The lists that could not be queued.
    pub failure_count: usize,
}

/// `HasActualFailures`.
fn has_actual_failures(result: &RefreshResult) -> bool {
    !result.success || result.failure_count > 0
}

/// The words of one kind in the messages.
fn plural(list_type: SmartListType) -> &'static str {
    match list_type {
        SmartListType::Playlist => "playlists",
        SmartListType::Collection => "collections",
    }
}

/// `RefreshAllPlaylistsAsync` / `RefreshAllCollectionsAsync`: every enabled
/// list of `list_type` in `lists` queued as a manual refresh. Queuing cannot
/// fail here, so the failure count is always zero.
fn enqueue_all(
    queue: &RefreshQueue,
    lists: Vec<SmartListDto>,
    list_type: SmartListType,
) -> RefreshResult {
    let started = Instant::now();
    let kind = plural(list_type);
    tracing::info!(
        total = lists.len(),
        "SmartLists: found {kind} for manual refresh"
    );
    if lists.is_empty() {
        let message = format!("No {kind} found to refresh");
        let log_message = format!(
            "{message} (completed in {}ms)",
            started.elapsed().as_millis()
        );
        tracing::info!("SmartLists: {log_message}");
        return RefreshResult {
            success: true,
            notification_message: message,
            log_message,
            success_count: 0,
            failure_count: 0,
        };
    }
    let (enabled, disabled): (Vec<_>, Vec<_>) = lists.into_iter().partition(|l| l.common().enabled);
    if !disabled.is_empty() {
        let names: Vec<String> = disabled
            .iter()
            .map(|l| format!("'{}'", l.common().name))
            .collect();
        tracing::debug!(count = disabled.len(), names = %names.join(", "), "SmartLists: skipping disabled {kind}");
    }
    tracing::info!(
        count = enabled.len(),
        "SmartLists: enqueuing enabled {kind}"
    );
    let enqueued = enabled.len();
    for list in enabled {
        queue.enqueue(RefreshQueueItem::new(
            list,
            RefreshOperation::Refresh,
            RefreshTriggerType::Manual,
        ));
    }
    let log_message = format!(
        "Enqueued {enqueued} {kind} for refresh (completed in {}ms)",
        started.elapsed().as_millis()
    );
    tracing::info!("SmartLists: {log_message}");
    RefreshResult {
        success: true,
        notification_message: format!(
            "Enqueued {enqueued} {kind} for refresh. They will be processed in the background."
        ),
        log_message,
        success_count: enqueued,
        failure_count: 0,
    }
}

/// `RefreshAllPlaylistsAsync`: every enabled playlist queued.
#[must_use]
pub fn refresh_all_playlists(store: &SmartListStore, queue: &RefreshQueue) -> RefreshResult {
    tracing::info!("SmartLists: enqueuing all smart playlists for manual refresh");
    let lists = store
        .read_all()
        .playlists
        .into_iter()
        .map(SmartListDto::Playlist)
        .collect();
    enqueue_all(queue, lists, SmartListType::Playlist)
}

/// `RefreshAllListsAsync`: every enabled playlist, then every enabled
/// collection, queued.
#[must_use]
pub fn refresh_all_lists(store: &SmartListStore, queue: &RefreshQueue) -> RefreshResult {
    let started = Instant::now();
    tracing::info!(
        "SmartLists: starting manual refresh of all smart lists (playlists and collections)"
    );
    let read = store.read_all();
    let enabled_playlists = read.playlists.iter().filter(|p| p.common.enabled).count();
    let enabled_collections = read.collections.iter().filter(|c| c.common.enabled).count();
    tracing::info!(
        playlists = enabled_playlists,
        collections = enabled_collections,
        total = enabled_playlists + enabled_collections,
        "SmartLists: found enabled lists"
    );
    let playlists = enqueue_all(
        queue,
        read.playlists
            .into_iter()
            .map(SmartListDto::Playlist)
            .collect(),
        SmartListType::Playlist,
    );
    let collections = enqueue_all(
        queue,
        read.collections
            .into_iter()
            .map(SmartListDto::Collection)
            .collect(),
        SmartListType::Collection,
    );
    let failed = has_actual_failures(&playlists) || has_actual_failures(&collections);
    let notification_message = if failed {
        format!(
            "List enqueue completed. Playlists: {}. Collections: {}.",
            playlists.notification_message, collections.notification_message
        )
    } else {
        "Enqueued all lists for refresh. They will be processed in the background.".to_owned()
    };
    let log_message = format!(
        "All lists enqueue completed. Playlists: {}. Collections: {}. (Total time: {}ms)",
        playlists.log_message,
        collections.log_message,
        started.elapsed().as_millis()
    );
    tracing::info!("SmartLists: {log_message}");
    RefreshResult {
        success: !failed,
        notification_message,
        log_message,
        success_count: playlists.success_count + collections.success_count,
        failure_count: playlists.failure_count + collections.failure_count,
    }
}

/// `RefreshSinglePlaylistAsync` / `RefreshSingleCollectionAsync`: the list
/// queued; the route answers upstream's message.
pub fn refresh_single(queue: &RefreshQueue, list: SmartListDto) -> &'static str {
    let item = RefreshQueueItem::new(list, RefreshOperation::Refresh, RefreshTriggerType::Manual);
    tracing::info!(list = %item.list_name, list_id = %item.list_id, "SmartLists: enqueuing single list for manual refresh");
    let message = match item.list_type {
        SmartListType::Playlist => {
            "Playlist refresh has been queued. It will be processed in the background."
        }
        SmartListType::Collection => {
            "Collection refresh has been queued. It will be processed in the background."
        }
    };
    queue.enqueue(item);
    message
}

#[cfg(test)]
mod tests;
