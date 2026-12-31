//! The cluster ownership one DVR capture holds: its recording row and its
//! tuner lease, claimed before the tuner opens and released however the
//! capture ends.
//!
//! On PostgreSQL two pods' timers can fire for the same showing; the claim
//! tables decide which pod records it, and a pod that loses its claim (its
//! row expired and another pod took over) stops its capture instead of
//! writing beside the new owner. On SQLite no ownership sits behind the
//! trait and [`HeldCapture`] is a no-op, the single process owning every
//! capture.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::stubs::RecordingOwnership;

/// How long a capture's ownership stays valid without a heartbeat.
pub(crate) const CAPTURE_CLAIM_TTL_MS: i64 = 60_000;

/// How often a held capture renews: a third of its lifetime, so two renewals
/// can fail before it expires.
fn renew_every(ttl_ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ttl_ms / 3).unwrap_or(1).max(1))
}

/// The ownership held while one capture runs.
pub(crate) struct HeldCapture {
    /// The cluster ownership, absent on SQLite (nothing to claim).
    ownership: Option<Arc<dyn RecordingOwnership>>,
    /// The firing timer's id, the recording row's key.
    recording_id: String,
    /// The recording row's fence.
    recording_token: i64,
    /// The tuner key and its fence, when the channel had one.
    tuner: Option<(String, i64)>,
    /// Set when a renewal found the ownership gone: the capture must stop.
    lost: Arc<AtomicBool>,
    /// The heartbeat task.
    renewal: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for HeldCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldCapture")
            .field("recording_id", &self.recording_id)
            .field("recording_token", &self.recording_token)
            .field("tuner", &self.tuner.as_ref().map(|(key, _)| key))
            .field("lost", &self.lost.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl HeldCapture {
    /// Claims the recording and its tuner for this pod, or `None` when another
    /// live owner has them. `on_lost` runs if a heartbeat later finds the
    /// claim gone (the capture cancels itself there).
    ///
    /// With no cluster ownership (SQLite) nothing is claimed and a no-op
    /// guard is returned.
    pub(crate) async fn acquire(
        ownership: Option<&Arc<dyn RecordingOwnership>>,
        recording_id: &str,
        channel_id: Option<&str>,
        tuner_key: Option<&str>,
        ttl_ms: i64,
        on_lost: impl FnOnce() + Send + 'static,
    ) -> Result<Option<Self>, ServiceError> {
        let Some(ownership) = ownership else {
            return Ok(Some(Self::local()));
        };
        let Some(recording_token) = ownership
            .claim_recording(recording_id, channel_id, ttl_ms)
            .await?
        else {
            return Ok(None);
        };
        let tuner = match tuner_key {
            Some(key) => match ownership.claim_tuner(key, recording_id, ttl_ms).await {
                Ok(Some(token)) => Some((key.to_owned(), token)),
                Ok(None) => {
                    let _ = ownership
                        .release_recording(recording_id, recording_token)
                        .await;
                    return Ok(None);
                }
                Err(error) => {
                    let _ = ownership
                        .release_recording(recording_id, recording_token)
                        .await;
                    return Err(error);
                }
            },
            None => None,
        };

        let lost = Arc::new(AtomicBool::new(false));
        let renewal = Self::renew(
            Arc::clone(ownership),
            recording_id,
            recording_token,
            tuner.clone(),
            ttl_ms,
            Arc::clone(&lost),
            on_lost,
        );
        Ok(Some(Self {
            ownership: Some(Arc::clone(ownership)),
            recording_id: recording_id.to_owned(),
            recording_token,
            tuner,
            lost,
            renewal: Some(renewal),
        }))
    }

    /// A guard over a single process: nothing to claim, nothing to renew.
    fn local() -> Self {
        Self {
            ownership: None,
            recording_id: String::new(),
            recording_token: 0,
            tuner: None,
            lost: Arc::new(AtomicBool::new(false)),
            renewal: None,
        }
    }

    /// The heartbeat task: renews the recording and tuner claims every third
    /// of their lifetime, and stops the capture when one is gone.
    fn renew(
        ownership: Arc<dyn RecordingOwnership>,
        recording_id: &str,
        recording_token: i64,
        tuner: Option<(String, i64)>,
        ttl_ms: i64,
        lost: Arc<AtomicBool>,
        on_lost: impl FnOnce() + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let recording_id = recording_id.to_owned();
        tokio::spawn(async move {
            let mut on_lost = Some(on_lost);
            let mut claim_lost = || {
                lost.store(true, Ordering::Release);
                if let Some(on_lost) = on_lost.take() {
                    on_lost();
                }
            };
            let mut ticker = tokio::time::interval(renew_every(ttl_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match ownership
                    .heartbeat_recording(&recording_id, recording_token, "recording", ttl_ms)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(
                            recording_id,
                            "live tv: the recording's cluster ownership was lost; stopping its capture"
                        );
                        claim_lost();
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(recording_id, %error, "live tv: recording ownership heartbeat failed");
                    }
                }
                if let Some((tuner_key, tuner_token)) = &tuner {
                    match ownership
                        .heartbeat_tuner(tuner_key, &recording_id, *tuner_token, ttl_ms)
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            tracing::warn!(
                                recording_id,
                                tuner = %tuner_key,
                                "live tv: the tuner lease was lost; stopping its capture"
                            );
                            claim_lost();
                            return;
                        }
                        Err(error) => {
                            tracing::warn!(recording_id, tuner = %tuner_key, %error, "live tv: tuner ownership heartbeat failed");
                        }
                    }
                }
            }
        })
    }

    /// Whether a heartbeat found the ownership gone.
    pub(crate) fn lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Releases the tuner and the recording (and stops renewing), best effort:
    /// an expired claim is already free.
    pub(crate) async fn release(mut self) {
        if let Some(renewal) = self.renewal.take() {
            renewal.abort();
        }
        let Some(ownership) = self.ownership.take() else {
            return;
        };
        if let Some((tuner_key, tuner_token)) = self.tuner.take()
            && let Err(error) = ownership.release_tuner(&tuner_key, tuner_token).await
        {
            tracing::warn!(tuner = %tuner_key, %error, "live tv: releasing the tuner lease failed");
        }
        if let Err(error) = ownership
            .release_recording(&self.recording_id, self.recording_token)
            .await
        {
            tracing::warn!(
                recording_id = %self.recording_id,
                %error,
                "live tv: releasing the recording ownership failed"
            );
        }
    }
}

impl Drop for HeldCapture {
    fn drop(&mut self) {
        if let Some(renewal) = self.renewal.take() {
            renewal.abort();
        }
    }
}
