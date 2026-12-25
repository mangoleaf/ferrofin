//! An open live stream whose id no client has been told.

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::media_info::LiveStreamRequest;

use crate::error::ServiceError;
use crate::library::MediaSourceManager;

/// An open live stream, closed once, when nothing holds it any more.
///
/// Each open counts one reader of the channel, whoever else watches it, and
/// the session layer releases only the ones a session reported. Until a client
/// has the id to report, the close is this value's alone:
/// - An open for a client holds the stream until the answer is on its way
///   ([`Self::keep`]), so one that fails, or whose client hung up, closes it.
/// - A transcode whose request named no stream holds the one it opened.
///   Upstream's `StreamState` owns it: `AcquireResources` opens it before
///   ffmpeg starts, and `StreamState.Dispose`, as ffmpeg exits, closes it. A
///   restart of the job takes a clone along, so the tuner stays open under it.
#[derive(Clone)]
pub struct HeldLiveStream(Arc<Hold>);

struct Hold {
    id: String,
    close: Mutex<Option<Close>>,
}

type Close = Pin<Box<dyn Future<Output = ()> + Send>>;

impl HeldLiveStream {
    /// Opens the live stream `request` names, and holds it.
    ///
    /// # Errors
    /// [`MediaSourceManager::open_live_stream`]'s, and an opened source without
    /// a live stream id.
    pub async fn open(
        media_sources: &Arc<dyn MediaSourceManager>,
        request: &LiveStreamRequest,
    ) -> Result<(MediaSourceInfo, Self), ServiceError> {
        let source = media_sources.open_live_stream(request).await?;
        let id = source
            .live_stream_id
            .clone()
            .ok_or_else(|| ServiceError::backend("the opened source has no live stream id"))?;
        Ok((source, Self::of(Arc::clone(media_sources), id)))
    }

    /// Holds the live stream `media_sources` has open under `id`.
    pub fn of(media_sources: Arc<dyn MediaSourceManager>, id: String) -> Self {
        let closing = id.clone();
        Self::new(id, async move {
            if let Err(error) = media_sources.close_live_stream(&closing).await {
                tracing::error!(live_stream_id = %closing, %error, "error closing a live stream");
            }
        })
    }

    /// Holds the open live stream `id`, which running `close` closes.
    pub fn new(id: String, close: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(Arc::new(Hold {
            id,
            close: Mutex::new(Some(Box::pin(close))),
        }))
    }

    /// The `LiveStreamId` the stream was opened under.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.0.id
    }

    /// Gives every hold up and leaves the stream open, for whoever now has its
    /// id to close.
    pub fn keep(self) {
        self.0
            .close
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    /// Lets go of the stream, and returns once it is closed when this was the
    /// last hold on it. A caller cancelled meanwhile does not stop the close.
    pub async fn release(self) {
        if let Some(mut last) = Arc::into_inner(self.0)
            && let Some(closing) = last.start_closing()
        {
            // The close logs its own failure; a panic is the hook's to log.
            let _ = closing.await;
        }
    }
}

impl Hold {
    /// Closes the stream on a task and trace of its own, the first time it is
    /// called.
    ///
    /// Without a runtime the server is gone, and its streams with it.
    fn start_closing(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let close = self
            .close
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let span = tracing::info_span!(
            parent: None,
            "close_live_stream",
            live_stream_id = %self.id,
            trigger = "api",
        );
        span.follows_from(tracing::Span::current());
        Some(runtime.spawn(tracing::Instrument::instrument(close, span)))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.start_closing();
    }
}

impl fmt::Debug for HeldLiveStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HeldLiveStream").field(&self.0.id).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn held() -> (HeldLiveStream, Arc<AtomicUsize>) {
        let closed = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&closed);
        let hold = HeldLiveStream::new("tuner_1".to_owned(), async move {
            tokio::task::yield_now().await;
            count.fetch_add(1, Ordering::SeqCst);
        });
        (hold, closed)
    }

    async fn wait_until_closed(closed: &AtomicUsize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while closed.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the live stream was left open");
    }

    #[tokio::test]
    async fn the_last_hold_released_closes_the_stream_once() {
        let (job, closed) = held();
        let restart = job.clone();
        job.release().await;
        assert_eq!(closed.load(Ordering::SeqCst), 0, "a restart still reads it");
        assert_eq!(restart.id(), "tuner_1");
        restart.release().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    /// A start that fails, or whose request hangs up, drops its hold.
    #[tokio::test]
    async fn a_dropped_hold_closes_the_stream_too() {
        let (hold, closed) = held();
        drop(hold);
        wait_until_closed(&closed).await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_kept_stream_stays_open() {
        let (hold, closed) = held();
        hold.keep();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(closed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_release_cancelled_midway_still_closes_the_stream() {
        let (hold, closed) = held();
        let mut release = Box::pin(hold.release());
        assert!(futures_util::poll!(release.as_mut()).is_pending());
        drop(release);
        wait_until_closed(&closed).await;
    }
}
