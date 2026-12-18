//! The projection worker: port of intro-skipper 12.0's `SegmentChange`
//! background service (`SegmentChange.ExecuteAsync`, `RetryDueAsync`,
//! `e29a760`). Every write that changes what an item serves journals its
//! publish ([`IntroSkipperStore::projection_work`]); the write's own caller
//! publishes it at once, and this worker publishes what that left behind:
//! a change made while `UpdateMediaSegments` was off, a publish that failed,
//! and work a restart interrupted.

use std::time::Duration;

use ferrofin_traits::intro_skipper::{self as intro_store, IntroSkipperStore};

use super::DetectSegmentsTask;

/// How often the journal is read for work whose backoff is over
/// (`SegmentChange.PollInterval`).
const POLL_INTERVAL: Duration = Duration::from_secs(10);

impl DetectSegmentsTask {
    /// `SegmentChange.ExecuteAsync`: publishes every journaled item once,
    /// whatever its backoff (the backoff protected the previous process, and
    /// a failure across a restart often clears), then the due ones every
    /// [`POLL_INTERVAL`] and whenever the settings are saved. Nothing is
    /// published while the plugin is disabled or `UpdateMediaSegments` is
    /// off: the work stays journaled, carries no backoff, and is published
    /// once publishing is on. A failure is logged and the item tried again;
    /// nothing here stops the server. Never ends.
    pub(super) async fn run_projections(&self) {
        self.publish_journaled(None).await;
        loop {
            tokio::select! {
                () = tokio::time::sleep(POLL_INTERVAL) => {}
                () = self.runtime.projection_nudge.notified() => {}
            }
            self.publish_journaled(Some(intro_store::now_ms())).await;
        }
    }

    /// Publishes the journaled items, or with `due` those whose next attempt
    /// is due by then (`RetryDueAsync`), one at a time.
    pub(super) async fn publish_journaled(&self, due: Option<i64>) {
        if !self.enabled().await || !self.load_config().await.update_media_segments {
            return;
        }
        let items = match self.actions.projection_items(due).await {
            Ok(items) => items,
            Err(err) => {
                tracing::error!(%err, "intro skipper: reading the segments still to publish failed; they are tried again");
                return;
            }
        };
        // One warning per pass, not per item: an outage fails them all.
        let mut failed = 0_usize;
        let mut last = None;
        for item_id in items {
            let store: &dyn IntroSkipperStore = self.actions.as_ref();
            match intro_store::refresh(store, self.media_segments.as_ref(), item_id).await {
                Ok(_) => tracing::debug!(%item_id, "intro skipper: published journaled segments"),
                Err(err) => {
                    tracing::debug!(%err, %item_id, "intro skipper: publishing journaled segments failed");
                    failed += 1;
                    last = Some(err);
                }
            }
        }
        if let Some(err) = last {
            tracing::warn!(%err, items = failed, "intro skipper: publishing journaled segments failed; the work remains pending and is tried again");
        }
    }
}
