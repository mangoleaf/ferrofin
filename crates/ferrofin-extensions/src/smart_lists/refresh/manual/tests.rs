// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

use std::sync::Arc;

use uuid::Uuid;

use super::super::status::RefreshStatusService;
use super::super::tests::{RecordingWorker, saved_playlist, temp_store};
use super::*;
use crate::smart_lists::model::SmartCollectionDto;

fn queue() -> RefreshQueue {
    RefreshQueue::new(
        Arc::new(RefreshStatusService::new()),
        Arc::new(RecordingWorker::default()),
    )
}

fn disable(store: &SmartListStore, mut playlist: crate::smart_lists::model::SmartPlaylistDto) {
    playlist.common.enabled = false;
    store.save_playlist(playlist).expect("save");
}

/// With no playlists, nothing is queued and the route says so.
#[test]
fn no_playlists_is_a_success_with_its_own_message() {
    let (store, _dir) = temp_store();
    let queue = queue();
    let result = refresh_all_playlists(&store, &queue);
    assert!(result.success);
    assert_eq!(result.notification_message, "No playlists found to refresh");
    assert_eq!(queue.queue_count(), 0);
}

/// Every enabled playlist is queued; disabled ones are skipped.
#[test]
fn every_enabled_playlist_is_queued() {
    let (store, _dir) = temp_store();
    saved_playlist(&store, "One");
    saved_playlist(&store, "Two");
    disable(&store, saved_playlist(&store, "Off"));
    let queue = queue();
    let result = refresh_all_playlists(&store, &queue);
    assert!(result.success);
    assert_eq!(result.success_count, 2);
    assert_eq!(
        result.notification_message,
        "Enqueued 2 playlists for refresh. They will be processed in the background."
    );
    assert_eq!(queue.queue_count(), 2);
}

/// Refreshing every list queues the enabled playlists and collections.
#[test]
fn every_list_is_queued() {
    let (store, _dir) = temp_store();
    saved_playlist(&store, "One");
    let mut collection = SmartCollectionDto::new("Box");
    collection.common.id = Some(Uuid::new_v4().to_string());
    store.save_collection(collection).expect("save");
    let queue = queue();
    let result = refresh_all_lists(&store, &queue);
    assert!(result.success);
    assert_eq!(
        result.notification_message,
        "Enqueued all lists for refresh. They will be processed in the background."
    );
    assert_eq!(result.success_count, 2);
    assert_eq!(queue.queue_count(), 2);
}

/// One list is queued as a manual refresh with its kind's message.
#[test]
fn a_single_list_is_queued_with_its_kinds_message() {
    let (store, _dir) = temp_store();
    let queue = queue();
    let message = refresh_single(
        &queue,
        SmartListDto::Playlist(saved_playlist(&store, "One")),
    );
    assert_eq!(
        message,
        "Playlist refresh has been queued. It will be processed in the background."
    );
    let mut collection = SmartCollectionDto::new("Box");
    collection.common.id = Some(Uuid::new_v4().to_string());
    let message = refresh_single(&queue, SmartListDto::Collection(collection));
    assert_eq!(
        message,
        "Collection refresh has been queued. It will be processed in the background."
    );
    assert_eq!(queue.queue_count(), 2);
}
