// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

use std::time::Duration;

use rstest::rstest;

use super::super::tests::RecordingWorker;
use super::*;
use crate::smart_lists::model::SmartPlaylistDto;

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

// Transliterated from jellyfin-smartlists-plugin's
// `Jellyfin.Plugin.SmartLists.Tests/Services/Shared/RefreshQueueMergeTests.cs` (v12.3.1.0);
// the C# expected values are the oracle. `None` is C#'s null: every user.
#[rstest]
#[case::full_refresh_widens_a_pending_user_scoped_refresh(Some(ids(&["a"])), None, None)]
#[case::pending_full_refresh_stays_full(None, Some(ids(&["a"])), None)]
#[case::two_user_scoped_refreshes_cover_both_users(
    Some(ids(&["a"])),
    Some(ids(&["A", "b"])),
    Some(ids(&["a", "b"]))
)]
fn merge_triggering_user_ids_cases(
    #[case] pending: Option<Vec<String>>,
    #[case] incoming: Option<Vec<String>>,
    #[case] expected: Option<Vec<String>>,
) {
    assert_eq!(
        merge_triggering_user_ids(pending, incoming.as_deref()),
        expected
    );
}

fn playlist(id: Uuid, name: &str) -> SmartListDto {
    let mut playlist = SmartPlaylistDto::new(name);
    playlist.common.id = Some(id.to_string());
    SmartListDto::Playlist(playlist)
}

fn entry(id: Uuid, users: Option<&[&str]>) -> RefreshQueueItem {
    let mut item = RefreshQueueItem::new(
        playlist(id, "List"),
        RefreshOperation::Refresh,
        RefreshTriggerType::Auto,
    );
    item.triggering_user_ids = users.map(ids);
    item
}

fn queue_with(worker: RecordingWorker) -> (Arc<RefreshQueue>, Arc<RecordingWorker>) {
    let worker = Arc::new(worker);
    let queue = Arc::new(RefreshQueue::new(
        Arc::new(RefreshStatusService::new()),
        Arc::clone(&worker) as _,
    ));
    (queue, worker)
}

/// An entry gets the list's id, name, kind and legacy user; a list without
/// an id gets a new one.
#[test]
fn an_entry_describes_its_list() {
    let id = Uuid::new_v4();
    let mut list = playlist(id, "Named");
    list.common_mut().user_id = Some("legacy".to_owned());
    let item = RefreshQueueItem::new(list, RefreshOperation::Create, RefreshTriggerType::Manual);
    assert_eq!(item.list_id, id.to_string());
    assert_eq!(item.list_name, "Named");
    assert_eq!(item.list_type, SmartListType::Playlist);
    assert_eq!(item.user_id.as_deref(), Some("legacy"));
    assert_eq!(item.triggering_user_ids, None);
    let mut nameless = SmartPlaylistDto::new("No id");
    nameless.common.id = None;
    let item = RefreshQueueItem::new(
        SmartListDto::Playlist(nameless),
        RefreshOperation::Refresh,
        RefreshTriggerType::Manual,
    );
    assert!(Uuid::parse_str(&item.list_id).is_ok());
}

/// A list already waiting is not queued twice; its scope is widened.
#[test]
fn a_waiting_list_is_widened_not_queued_twice() {
    let (queue, _) = queue_with(RecordingWorker::default());
    let id = Uuid::new_v4();
    queue.enqueue(entry(id, Some(&["u1"])));
    queue.enqueue(entry(id, Some(&["U1", "u2"])));
    assert_eq!(queue.queue_count(), 1);
    let waiting = queue.entries().front().cloned().expect("waiting");
    assert_eq!(waiting.triggering_user_ids, Some(ids(&["u1", "u2"])));
    queue.enqueue(entry(id, None));
    assert_eq!(
        queue
            .entries()
            .front()
            .expect("waiting")
            .triggering_user_ids,
        None
    );
    queue.enqueue(entry(Uuid::new_v4(), None));
    assert_eq!(queue.queue_count(), 2);
}

/// The consumer runs the entries in order, each one's status ending in the
/// history, and clears the drain once the queue is empty.
#[tokio::test]
async fn entries_run_in_order_and_end_in_the_history() {
    let (queue, worker) = queue_with(RecordingWorker::default());
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    queue.enqueue(entry(first, None));
    queue.enqueue(entry(second, None));
    let mut drain = Drain::new(Arc::clone(&queue.pending));
    assert!(queue.run_next(&mut drain).await);
    // Mid-drain, the invalidations are kept for the consumer.
    queue.invalidate_container(Uuid::new_v4());
    assert_eq!(queue.pending.take().len(), 1);
    assert!(queue.run_next(&mut drain).await);
    assert!(!queue.run_next(&mut drain).await);
    assert_eq!(worker.ids(), vec![first.to_string(), second.to_string()]);
    let history = queue
        .status()
        .list_history(&first.to_string())
        .expect("history");
    assert!(history.success);
    assert_eq!(history.trigger_type, RefreshTriggerType::Auto);
    assert!(queue.currently_processing().is_none());
    // Idle again: an invalidation has no drain to correct.
    queue.invalidate_user_data(Uuid::new_v4(), Uuid::new_v4());
    assert!(queue.pending.take().is_empty());
}

/// A failed refresh is a failed history entry with the error's message.
#[tokio::test]
async fn a_failed_refresh_records_its_error() {
    let (queue, _) = queue_with(RecordingWorker {
        fail: Some("the pool could not be read".to_owned()),
        ..RecordingWorker::default()
    });
    let id = Uuid::new_v4();
    queue.enqueue(entry(id, None));
    let mut drain = Drain::detached();
    assert!(queue.run_next(&mut drain).await);
    let history = queue
        .status()
        .list_history(&id.to_string())
        .expect("history");
    assert!(!history.success);
    assert!(
        history
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("the pool could not be read"))
    );
}

/// A worker that panics.
struct PanickingWorker;

#[async_trait]
impl QueueWorker for PanickingWorker {
    async fn process(
        &self,
        _item: &RefreshQueueItem,
        _drain: &mut Drain,
        _status: &Arc<RefreshStatusService>,
    ) -> Result<(), ServiceError> {
        panic!("the refresh fell over");
    }
}

/// A refresh that panics fails its entry; the queue goes on.
#[tokio::test]
async fn a_panicking_refresh_fails_its_entry() {
    let queue = RefreshQueue::new(
        Arc::new(RefreshStatusService::new()),
        Arc::new(PanickingWorker),
    );
    let id = Uuid::new_v4();
    queue.enqueue(entry(id, None));
    assert!(queue.run_next(&mut Drain::detached()).await);
    let history = queue
        .status()
        .list_history(&id.to_string())
        .expect("history");
    assert!(!history.success);
    assert_eq!(
        history.error_message.as_deref(),
        Some("the refresh fell over")
    );
}

/// No entry runs while the processing lock is held.
#[tokio::test]
async fn the_processing_lock_holds_the_queue() {
    let (queue, worker) = queue_with(RecordingWorker::default());
    let held = queue.acquire_processing_lock().await;
    queue.enqueue(entry(Uuid::new_v4(), None));
    let started = queue.start().expect("start");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(worker.ids().is_empty(), "ran under the lock");
    drop(held);
    for _ in 0..200 {
        if !worker.ids().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(worker.ids().len(), 1);
    started.abort();
}

/// The started consumer picks up what is queued later.
#[tokio::test]
async fn the_consumer_wakes_for_new_entries() {
    let (queue, worker) = queue_with(RecordingWorker::default());
    let started = queue.start().expect("start");
    tokio::time::sleep(Duration::from_millis(20)).await;
    queue.enqueue(entry(Uuid::new_v4(), None));
    for _ in 0..200 {
        if !worker.ids().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(worker.ids().len(), 1);
    started.abort();
}
