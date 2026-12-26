// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The refresh queue (`Services/Shared/RefreshQueueService.cs`): every
//! refresh, manual, automatic or scheduled, goes through one queue whose
//! single consumer runs them one at a time, first in first out, a list
//! queued twice merged into one entry.
//!
//! A drain (the run from the first entry until the queue is empty again)
//! keeps one [`RefreshCache`] and one set of pools per user
//! ([`Drain`]), so lists refreshed together read the library once. What
//! changes mid-drain reaches those caches as an [`Invalidation`], applied
//! by the consumer before each user's refresh (upstream invalidates its
//! concurrent dictionaries in place; here only the consumer touches the
//! caches).

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_traits::error::ServiceError;
use futures_util::FutureExt as _;
use tracing::Instrument as _;
use uuid::Uuid;

use super::super::factory::RefreshCache;
use super::super::model::{RefreshTriggerType, SmartListDto, SmartListType};
use super::super::playlists::MediaTypesKey;
use super::super::service::RefreshOperation;
use super::status::RefreshStatusService;
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;

/// What a refresh reports as it goes: `(processed, total)`.
pub type ProgressFn = dyn Fn(usize, usize) + Send + Sync;

/// One entry of the queue (`RefreshQueueItem`).
#[derive(Debug, Clone)]
pub struct RefreshQueueItem {
    /// The list; the queue's de-duplication key.
    pub list_id: String,
    /// Its name.
    pub list_name: String,
    /// Its kind.
    pub list_type: SmartListType,
    /// What it was queued for.
    pub operation: RefreshOperation,
    /// The list as it was when queued; the queue reloads it from the store.
    pub list_data: SmartListDto,
    /// The list's legacy single user.
    pub user_id: Option<String>,
    /// The users whose data changed (a user-data refresh); `None` refreshes
    /// every user's playlist.
    pub triggering_user_ids: Option<Vec<String>>,
    /// What started it.
    pub trigger_type: RefreshTriggerType,
    /// When it was queued.
    pub queued_at: DateTime<Utc>,
}

impl RefreshQueueItem {
    /// An entry refreshing `list` for `operation`, started by
    /// `trigger_type`: the list's id (a new one when it has none), name,
    /// kind and legacy user.
    #[must_use]
    pub fn new(
        list: SmartListDto,
        operation: RefreshOperation,
        trigger_type: RefreshTriggerType,
    ) -> Self {
        let common = list.common();
        Self {
            list_id: common
                .id
                .clone()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            list_name: common.name.clone(),
            list_type: list.list_type(),
            operation,
            user_id: common.user_id.clone(),
            triggering_user_ids: None,
            trigger_type,
            queued_at: Utc::now(),
            list_data: list,
        }
    }
}

/// `MergeTriggeringUserIds`: the user scope of two refreshes of one list;
/// `None` (every user) wins, else both sets, case-blind, in order.
#[must_use]
pub fn merge_triggering_user_ids(
    pending: Option<Vec<String>>,
    incoming: Option<&[String]>,
) -> Option<Vec<String>> {
    let (mut pending, incoming) = (pending?, incoming?);
    // `Union` keeps the first spelling of each id, pending ones first.
    let mut merged: Vec<String> = Vec::with_capacity(pending.len() + incoming.len());
    for id in pending.drain(..).chain(incoming.iter().cloned()) {
        if !merged.iter().any(|m| equals_ordinal_ignore_case(m, &id)) {
            merged.push(id);
        }
    }
    Some(merged)
}

// ---- Mid-drain invalidations ----

/// A change to the caches of the drain under way.
#[derive(Debug, Clone)]
pub enum Invalidation {
    /// `InvalidateUserData`: one item's data for one user changed.
    UserData {
        /// The item.
        item: Uuid,
        /// The user.
        user: Uuid,
    },
    /// `InvalidateContainerChildCaches`: an item was added or removed, so
    /// the child lists of its containers are stale.
    ContainerChildren {
        /// The item.
        item: Uuid,
        /// Its row, when it still exists.
        row: Option<Box<BaseItemEntity>>,
    },
    /// A folder gained or lost a child: its own child lists are stale.
    Container(Uuid),
}

/// The invalidations waiting for the consumer. They are only kept while a
/// drain is under way: an idle queue has no caches to correct.
#[derive(Default)]
pub struct PendingInvalidations {
    active: AtomicBool,
    list: Mutex<Vec<Invalidation>>,
}

impl PendingInvalidations {
    fn lock(&self) -> MutexGuard<'_, Vec<Invalidation>> {
        self.list.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records `invalidation` for the drain under way, if any.
    pub fn push(&self, invalidation: Invalidation) {
        if self.active.load(Ordering::Acquire) {
            self.lock().push(invalidation);
        }
    }

    fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
        if !active {
            self.lock().clear();
        }
    }

    fn take(&self) -> Vec<Invalidation> {
        std::mem::take(&mut *self.lock())
    }
}

/// The caches of one drain: per user, the [`RefreshCache`] and the pools
/// read for each [`MediaTypesKey`] (upstream's `_refreshCaches` and
/// `_userCaches`).
pub struct Drain {
    caches: HashMap<Uuid, RefreshCache>,
    pools: HashMap<Uuid, HashMap<MediaTypesKey, Vec<Uuid>>>,
    pending: Arc<PendingInvalidations>,
}

impl Drain {
    /// A drain fed by `pending`.
    #[must_use]
    pub fn new(pending: Arc<PendingInvalidations>) -> Self {
        Self {
            caches: HashMap::new(),
            pools: HashMap::new(),
            pending,
        }
    }

    /// A drain of its own, for one refresh outside the queue.
    #[must_use]
    pub fn detached() -> Self {
        Self::new(Arc::default())
    }

    /// Applies the invalidations recorded since the last call.
    pub fn apply_pending(&mut self) {
        for invalidation in self.pending.take() {
            match invalidation {
                Invalidation::UserData { item, user } => {
                    for cache in self.caches.values_mut() {
                        cache.invalidate_user_data(item, user);
                    }
                }
                Invalidation::ContainerChildren { item, row } => {
                    let mut dropped = 0;
                    for cache in self.caches.values_mut() {
                        dropped += cache.invalidate_container_children(item, row.as_deref());
                    }
                    if dropped > 0 {
                        tracing::debug!(
                            item_id = %item,
                            dropped,
                            "SmartLists: dropped cached container child lists after a library change"
                        );
                    }
                }
                Invalidation::Container(id) => {
                    for cache in self.caches.values_mut() {
                        cache.invalidate_container(id);
                    }
                }
            }
        }
    }

    /// `GetOrCreateRefreshCacheForUser`.
    pub fn cache(&mut self, user: Uuid) -> &mut RefreshCache {
        self.caches.entry(user).or_default()
    }

    /// The pool cached for `user` under `key`.
    #[must_use]
    pub fn pool(&self, user: Uuid, key: &MediaTypesKey) -> Option<&Vec<Uuid>> {
        self.pools.get(&user)?.get(key)
    }

    /// Caches `user`'s pool under `key`.
    pub fn set_pool(&mut self, user: Uuid, key: MediaTypesKey, ids: Vec<Uuid>) {
        self.pools.entry(user).or_default().insert(key, ids);
    }

    /// `InvalidateContainerMediaCaches`: every user's pools whose media
    /// types include `media_type` (a container kind just written) go.
    pub fn invalidate_container_media(&mut self, media_type: &str) {
        for pools in self.pools.values_mut() {
            pools.retain(|key, _| !key.contains_type(media_type));
        }
    }

    /// The end of one list's refresh: the ancestor memos go.
    pub fn end_list(&mut self) {
        for cache in self.caches.values_mut() {
            cache.clear_ancestor_memo();
        }
    }

    /// `ClearCache`: the end of the drain.
    pub fn clear(&mut self) {
        if !self.pools.is_empty() {
            tracing::debug!(
                users = self.pools.len(),
                "SmartLists: cleared all user caches"
            );
        }
        self.pools.clear();
        self.caches.clear();
    }
}

// ---- The queue ----

/// Runs one queue entry (`ProcessRefreshAsync` and what it calls).
#[async_trait]
pub trait QueueWorker: Send + Sync {
    /// Refreshes `item`'s list in `drain`, reporting progress to `status`.
    ///
    /// # Errors
    /// The refresh failed; the entry's status records the message.
    async fn process(
        &self,
        item: &RefreshQueueItem,
        drain: &mut Drain,
        status: &Arc<RefreshStatusService>,
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe(_: &dyn QueueWorker) {}

/// `RefreshQueueService`.
pub struct RefreshQueue {
    queue: Mutex<VecDeque<RefreshQueueItem>>,
    wake: tokio::sync::Notify,
    processing: Arc<tokio::sync::Mutex<()>>,
    current: Mutex<Option<RefreshQueueItem>>,
    status: Arc<RefreshStatusService>,
    pending: Arc<PendingInvalidations>,
    worker: Arc<dyn QueueWorker>,
}

impl RefreshQueue {
    /// A queue reporting to `status`, running its entries through `worker`.
    /// Nothing runs until [`Self::start`].
    #[must_use]
    pub fn new(status: Arc<RefreshStatusService>, worker: Arc<dyn QueueWorker>) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            wake: tokio::sync::Notify::new(),
            processing: Arc::new(tokio::sync::Mutex::new(())),
            current: Mutex::new(None),
            status,
            pending: Arc::default(),
            worker,
        }
    }

    pub(crate) fn entries(&self) -> MutexGuard<'_, VecDeque<RefreshQueueItem>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The status the queue reports to.
    #[must_use]
    pub fn status(&self) -> &Arc<RefreshStatusService> {
        &self.status
    }

    /// Starts the consumer on the current runtime (upstream's constructor
    /// starts `ProcessQueueAsync`).
    ///
    /// # Errors
    /// There is no runtime to run it on.
    pub fn start(self: &Arc<Self>) -> Result<tokio::task::JoinHandle<()>, ServiceError> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|e| ServiceError::backend(format!("no runtime for the refresh queue: {e}")))?;
        let queue = Arc::clone(self);
        tracing::info!("SmartLists: refresh queue started");
        Ok(runtime.spawn(async move { queue.run().await }))
    }

    /// `EnqueueOperation`: queues `item`, or, when its list is already
    /// waiting, widens the waiting entry's user scope instead.
    pub fn enqueue(&self, mut item: RefreshQueueItem) {
        {
            let mut queue = self.entries();
            if let Some(waiting) = queue.iter_mut().find(|w| w.list_id == item.list_id) {
                // A refresh scoped to some users must not swallow a broader
                // one: the waiting entry is widened instead.
                waiting.triggering_user_ids = merge_triggering_user_ids(
                    waiting.triggering_user_ids.take(),
                    item.triggering_user_ids.as_deref(),
                );
                tracing::debug!(list_id = %item.list_id, list = %item.list_name, "SmartLists: list is already queued, skipping duplicate");
                return;
            }
            item.queued_at = Utc::now();
            tracing::debug!(operation = ?item.operation, list_id = %item.list_id, list = %item.list_name, list_type = %item.list_type, "SmartLists: enqueued operation");
            queue.push_back(item);
        }
        self.wake.notify_one();
    }

    /// `AcquireProcessingLockAsync`: while held, no queue entry runs. The
    /// deletes hold it so the queue cannot rebuild what they delete.
    pub async fn acquire_processing_lock(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.processing).lock_owned().await
    }

    /// `GetQueueCount`: the waiting entries, the running one left out.
    #[must_use]
    pub fn queue_count(&self) -> usize {
        self.entries().len()
    }

    /// `GetCurrentlyProcessing`.
    #[must_use]
    pub fn currently_processing(&self) -> Option<RefreshQueueItem> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `InvalidateUserData`.
    pub fn invalidate_user_data(&self, item: Uuid, user: Uuid) {
        self.pending.push(Invalidation::UserData { item, user });
    }

    /// `InvalidateContainerChildCaches` for `item`, with its row when it
    /// still exists.
    pub fn invalidate_container_children(&self, item: Uuid, row: Option<BaseItemEntity>) {
        self.pending.push(Invalidation::ContainerChildren {
            item,
            row: row.map(Box::new),
        });
    }

    /// Drops the cached child lists of the folder `id`.
    pub fn invalidate_container(&self, id: Uuid) {
        self.pending.push(Invalidation::Container(id));
    }

    /// `ProcessQueueAsync`: the consumer, until the runtime stops.
    async fn run(self: Arc<Self>) {
        let mut drain = Drain::new(Arc::clone(&self.pending));
        loop {
            let notified = self.wake.notified();
            if !self.run_next(&mut drain).await {
                notified.await;
            }
        }
    }

    /// Runs the next entry, if there is one, under the processing lock;
    /// clears the drain's caches once the queue is empty. Returns whether an
    /// entry ran.
    pub async fn run_next(&self, drain: &mut Drain) -> bool {
        let Some(item) = self.entries().pop_front() else {
            return false;
        };
        {
            let _lock = self.processing.lock().await;
            self.pending.set_active(true);
            *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(item.clone());
            let span = tracing::info_span!(parent: None, "smart_lists_refresh", task = "SmartLists refresh", list_id = %item.list_id);
            self.process_item(&item, drain).instrument(span).await;
            *self.current.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        if self.entries().is_empty() {
            drain.clear();
            self.pending.set_active(false);
        }
        true
    }

    /// `ProcessQueueItemAsync`: the entry's status from start to end.
    async fn process_item(&self, item: &RefreshQueueItem, drain: &mut Drain) {
        let started = Instant::now();
        tracing::info!(operation = ?item.operation, list_id = %item.list_id, list = %item.list_name, "SmartLists: processing operation");
        self.status.start_operation(
            &item.list_id,
            &item.list_name,
            item.list_type,
            item.trigger_type,
            0,
        );
        let outcome = AssertUnwindSafe(self.worker.process(item, drain, &self.status))
            .catch_unwind()
            .await;
        let elapsed = started.elapsed();
        match outcome {
            Ok(Ok(())) => {
                // Upstream's warnings come from external lists, not fetched yet.
                self.status
                    .complete_operation(&item.list_id, true, elapsed, None);
                tracing::info!(operation = ?item.operation, list_id = %item.list_id, list = %item.list_name, elapsed_ms = elapsed.as_millis(), "SmartLists: completed operation");
            }
            Ok(Err(error)) => {
                self.status.complete_operation(
                    &item.list_id,
                    false,
                    elapsed,
                    Some(error.to_string()),
                );
                tracing::error!(operation = ?item.operation, list_id = %item.list_id, list = %item.list_name, %error, "SmartLists: error processing operation");
            }
            Err(panic) => {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_else(|| "the refresh panicked".to_owned());
                self.status.complete_operation(
                    &item.list_id,
                    false,
                    elapsed,
                    Some(message.clone()),
                );
                tracing::error!(operation = ?item.operation, list_id = %item.list_id, list = %item.list_name, error = %message, "SmartLists: error processing operation");
            }
        }
        drain.end_list();
    }
}

#[cfg(test)]
mod tests;
