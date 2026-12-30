//! The durable cross-pod bus: an outbox table, with `LISTEN`/`NOTIFY` as a
//! wake-up.
//!
//! The table is the source of truth and the notification is a hint carrying
//! only a message id (`HA-02`, section 3 of the design). So the 8000-byte
//! `NOTIFY` limit never applies, and a lost notification only delays delivery
//! until the next poll: a pod that was restarting or disconnected misses the
//! hint, never the message. Consumers are at-least-once and their handlers must
//! be idempotent.
//!
//! One [`Watcher`] per pod holds the pod's single `LISTEN` connection,
//! reconnects with bounded backoff when it is lost, and wakes every
//! [`Consumer`] that shares it. A pod whose `LISTEN` cannot be opened falls back
//! to polling without refusing to start.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

pub use ferrofin_db::cluster::BusMessage;
use ferrofin_db::cluster::{self, Listener};
use ferrofin_db::sql::{Backend, Tx};
use ferrofin_db::{Database, DbError};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The default cap on one payload: a body over it is refused and the caller
/// publishes a "changed" hint instead.
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = cluster::BUS_MAX_PAYLOAD_BYTES;
/// How long a message stays on the bus by default.
pub const DEFAULT_RETENTION_MS: i64 = cluster::BUS_DEFAULT_RETENTION_MS;
/// The fallback poll interval when no notification arrives.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// How many messages one read takes.
pub const DEFAULT_READ_LIMIT: i64 = 256;
/// How often a consumer prunes expired bus rows by default.
pub const DEFAULT_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
/// The first delay before reconnecting a lost listener.
const RECONNECT_MIN: Duration = Duration::from_millis(100);
/// The longest delay between listener reconnect attempts.
const RECONNECT_MAX: Duration = Duration::from_secs(5);

/// Why a bus operation failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The database refused the statement.
    #[error(transparent)]
    Database(#[from] DbError),
    /// The payload is over the cap.
    #[error(
        "the bus payload is {bytes} bytes, over the {max}-byte cap: publish a change hint instead"
    )]
    PayloadTooLarge {
        /// The payload's size.
        bytes: usize,
        /// The configured cap.
        max: usize,
    },
    /// The payload is not a valid envelope.
    #[error("the bus payload is not a valid envelope: {0}")]
    Envelope(#[from] serde_json::Error),
    /// The envelope is a version this build does not read.
    #[error("the bus envelope is version {found}, this build reads version {expected}")]
    UnsupportedVersion {
        /// The version the payload declares.
        found: u32,
        /// [`Envelope::VERSION`].
        expected: u32,
    },
    /// A timing or size limit is not positive.
    #[error("invalid bus limit: {0}")]
    InvalidLimit(String),
}

/// The JSON envelope every payload carries (section 3.2 of the design):
/// `{"v":1,"kind":"invalidate","cache":"auth","key":"user:…"}`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Envelope {
    /// The envelope format version.
    pub v: u32,
    /// The message kind (`invalidate`, `session`, `syncplay`, …).
    pub kind: String,
    /// The kind's own fields.
    #[serde(flatten)]
    pub body: serde_json::Map<String, serde_json::Value>,
}

impl Envelope {
    /// The only format version this build writes.
    pub const VERSION: u32 = 1;

    /// An empty envelope of `kind`.
    #[must_use]
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            v: Self::VERSION,
            kind: kind.into(),
            body: serde_json::Map::new(),
        }
    }

    /// Adds one field. `v` and `kind` are reserved for the envelope header and
    /// are ignored here.
    #[must_use]
    pub fn with(mut self, name: &str, value: impl Into<serde_json::Value>) -> Self {
        if name != "v" && name != "kind" {
            self.body.insert(name.to_owned(), value.into());
        }
        self
    }

    /// The JSON text to publish.
    ///
    /// # Errors
    /// A serialisation error, which a map of JSON values cannot cause.
    pub fn payload(&self) -> Result<String, Error> {
        Ok(serde_json::to_string(self)?)
    }

    /// Reads a payload back.
    ///
    /// # Errors
    /// The payload is not JSON, not an envelope, or another format version.
    pub fn parse(payload: &str) -> Result<Self, Error> {
        let envelope: Self = serde_json::from_str(payload)?;
        if envelope.v != Self::VERSION {
            return Err(Error::UnsupportedVersion {
                found: envelope.v,
                expected: Self::VERSION,
            });
        }
        Ok(envelope)
    }
}

/// Refuses a payload over `max` bytes.
fn check_size(payload: &str, max: usize) -> Result<(), Error> {
    if max == 0 {
        return Err(Error::InvalidLimit(
            "max_payload_bytes must be positive".to_owned(),
        ));
    }
    if payload.len() > max {
        return Err(Error::PayloadTooLarge {
            bytes: payload.len(),
            max,
        });
    }
    Ok(())
}

/// Publishes one message through `transaction`, inside the caller's
/// transaction, with the default cap. On PostgreSQL this also raises the
/// channel notification and takes the publish lock in the same transaction.
///
/// # Errors
/// The payload is over the cap, or a database error.
pub async fn publish(
    transaction: &mut Tx<'_>,
    topic: &str,
    key: Option<&str>,
    payload: &str,
    ttl_ms: i64,
) -> Result<i64, Error> {
    check_size(payload, DEFAULT_MAX_PAYLOAD_BYTES)?;
    Ok(cluster::publish(
        transaction,
        DEFAULT_MAX_PAYLOAD_BYTES,
        topic,
        key,
        payload,
        ttl_ms,
    )
    .await?)
}

/// The shared `LISTEN` watcher of one pod: one connection for every consumer,
/// reconnecting with bounded backoff, waking all its subscribers by bumping a
/// watch generation.
#[derive(Clone)]
pub struct Watcher {
    inner: Arc<WatcherInner>,
}

struct WatcherInner {
    generation: watch::Sender<u64>,
    connected: AtomicBool,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for Watcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watcher")
            .field("connected", &self.connected())
            .finish_non_exhaustive()
    }
}

impl Drop for WatcherInner {
    fn drop(&mut self) {
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

impl Watcher {
    /// Starts the pod's watcher for `db`. On SQLite there is nothing to listen
    /// to and no task is spawned; on PostgreSQL the task connects, reconnects
    /// after a loss, and logs failures while consumers fall back to polling.
    #[must_use]
    pub fn new(db: Database) -> Self {
        let (generation, _) = watch::channel(0_u64);
        let inner = Arc::new(WatcherInner {
            generation,
            connected: AtomicBool::new(false),
            task: Mutex::new(None),
        });
        if db.backend() == Backend::Postgres {
            let weak = Arc::downgrade(&inner);
            let handle = tokio::spawn(run_watcher(db, weak));
            *inner.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
        }
        Self { inner }
    }

    /// A receiver that observes a new generation after each notification.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.generation.subscribe()
    }

    /// Whether the pod's listener connection is currently open.
    #[must_use]
    pub fn connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }
}

/// The listener task: connect, wait, publish a wake-up on every notification,
/// and reconnect with bounded exponential backoff after a failure.
async fn run_watcher(db: Database, weak: Weak<WatcherInner>) {
    let mut backoff = RECONNECT_MIN;
    loop {
        if weak.upgrade().is_none() {
            return;
        }
        match Listener::connect(&db).await {
            Ok(Some(mut listener)) => {
                backoff = RECONNECT_MIN;
                if let Some(inner) = weak.upgrade() {
                    inner.connected.store(true, Ordering::SeqCst);
                }
                loop {
                    match listener.recv().await {
                        Ok(_) => {
                            if let Some(inner) = weak.upgrade() {
                                inner.generation.send_modify(|generation| {
                                    *generation = generation.wrapping_add(1);
                                });
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                "the bus listener failed; polling until it reconnects"
                            );
                            break;
                        }
                    }
                }
                if let Some(inner) = weak.upgrade() {
                    inner.connected.store(false, Ordering::SeqCst);
                }
            }
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "the bus listener could not connect; polling until it reconnects"
                );
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

/// Waits for the next notification on a consumer's subscription, or forever
/// when the consumer has no watcher.
async fn next_wake(wake: &mut Option<watch::Receiver<u64>>) {
    match wake {
        Some(rx) => {
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

/// A handle on the bus for one pod.
#[derive(Debug, Clone)]
pub struct Bus {
    db: Database,
    instance_id: String,
    max_payload_bytes: usize,
    retention_ms: i64,
    watcher: Arc<OnceLock<Watcher>>,
}

impl Bus {
    /// A bus for `instance_id` with the default cap and retention.
    #[must_use]
    pub fn new(db: Database, instance_id: impl Into<String>) -> Self {
        Self {
            db,
            instance_id: instance_id.into(),
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            retention_ms: DEFAULT_RETENTION_MS,
            watcher: Arc::new(OnceLock::new()),
        }
    }

    /// Changes the payload cap and the retention. Both are checked when used:
    /// the cap must be positive and the retention must not be negative.
    #[must_use]
    pub fn with_limits(mut self, max_payload_bytes: usize, retention_ms: i64) -> Self {
        self.max_payload_bytes = max_payload_bytes;
        self.retention_ms = retention_ms;
        self
    }

    /// This pod's instance id, the owner of its cursors.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// The pod's shared watcher, created on first use and shared by every clone
    /// of this `Bus`: consumers of all topics get the same `LISTEN` connection.
    /// Create one `Bus` per pod (or share its clones) so one connection is held.
    #[must_use]
    pub fn watcher(&self) -> Watcher {
        self.watcher
            .get_or_init(|| Watcher::new(self.db.clone()))
            .clone()
    }

    /// Publishes one message in its own transaction and returns its id.
    ///
    /// # Errors
    /// The payload is over the cap, a limit is invalid, or a database error.
    pub async fn publish(
        &self,
        topic: &str,
        key: Option<&str>,
        payload: &str,
    ) -> Result<i64, Error> {
        check_size(payload, self.max_payload_bytes)?;
        if self.retention_ms < 0 {
            return Err(Error::InvalidLimit(
                "retention_ms must not be negative".to_owned(),
            ));
        }
        let mut transaction = self
            .db
            .writer()
            .begin_write()
            .await
            .map_err(DbError::from)?;
        let id = cluster::publish(
            &mut transaction,
            self.max_payload_bytes,
            topic,
            key,
            payload,
            self.retention_ms,
        )
        .await?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok(id)
    }

    /// The unexpired messages after `after_id`, oldest first, `topics` empty
    /// meaning every topic.
    ///
    /// # Errors
    /// A database error, or an invalid limit.
    pub async fn read(
        &self,
        after_id: i64,
        topics: &[&str],
        limit: i64,
    ) -> Result<Vec<BusMessage>, Error> {
        let mut connection = self.db.pool().acquire().await.map_err(DbError::from)?;
        Ok(cluster::read_since(&mut connection, after_id, topics, limit).await?)
    }

    /// The messages after `after_id` including expired ones, for a consumer to
    /// notice expiry before retention removes the row.
    async fn pending(
        &self,
        after_id: i64,
        topics: &[&str],
        limit: i64,
    ) -> Result<Vec<cluster::PendingMessage>, Error> {
        let mut connection = self.db.pool().acquire().await.map_err(DbError::from)?;
        Ok(cluster::pending_after(&mut connection, after_id, topics, limit).await?)
    }

    /// The highest id written, 0 on an empty bus.
    ///
    /// # Errors
    /// A database error.
    pub async fn max_id(&self) -> Result<i64, Error> {
        let mut connection = self.db.pool().acquire().await.map_err(DbError::from)?;
        Ok(cluster::max_id(&mut connection).await?)
    }

    /// The lowest id still on the bus.
    ///
    /// # Errors
    /// A database error.
    pub async fn min_id(&self) -> Result<Option<i64>, Error> {
        let mut connection = self.db.pool().acquire().await.map_err(DbError::from)?;
        Ok(cluster::min_id(&mut connection).await?)
    }

    /// The highest id retention removed for `topic`, 0 when none.
    ///
    /// # Errors
    /// A database error.
    pub async fn pruned_before(&self, topic: &str) -> Result<i64, Error> {
        let mut connection = self.db.pool().acquire().await.map_err(DbError::from)?;
        Ok(cluster::pruned_before(&mut connection, topic).await?)
    }

    /// This pod's saved read position for `topic`.
    ///
    /// # Errors
    /// A database error.
    pub async fn cursor(&self, topic: &str) -> Result<Option<i64>, Error> {
        let mut connection = self.db.pool().acquire().await.map_err(DbError::from)?;
        Ok(cluster::cursor(&mut connection, &self.instance_id, topic).await?)
    }

    /// Saves this pod's read position for `topic`.
    ///
    /// # Errors
    /// A database error.
    pub async fn save_cursor(&self, topic: &str, last_seen_id: i64) -> Result<(), Error> {
        let mut transaction = self
            .db
            .writer()
            .begin_write()
            .await
            .map_err(DbError::from)?;
        cluster::save_cursor(&mut transaction, &self.instance_id, topic, last_seen_id).await?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok(())
    }

    /// Deletes the expired messages and records their per-topic retention
    /// watermark. Every pod may run it; the caller should throttle it.
    ///
    /// # Errors
    /// A database error.
    pub async fn prune(&self) -> Result<u64, Error> {
        let mut transaction = self
            .db
            .writer()
            .begin_write()
            .await
            .map_err(DbError::from)?;
        let deleted = cluster::prune(&mut transaction).await?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok(deleted)
    }
}

/// What a consumer does with one message. It can be called twice for the same
/// message (reconnect, cursor replay), so it must be idempotent.
#[async_trait::async_trait]
pub trait Handler: Send + Sync {
    /// Applies one message.
    ///
    /// # Errors
    /// Whatever the application failed with; the consumer stops, keeps its
    /// cursor before the message and retries it on the next start.
    async fn handle(&self, message: &BusMessage) -> Result<(), Error>;

    /// Called when this pod's cursor is older than the oldest retained message:
    /// some events are gone, so every process-local cache must be flushed.
    ///
    /// # Errors
    /// Whatever the application failed with.
    async fn flush(&self) -> Result<(), Error> {
        Ok(())
    }
}

/// One topic's consumer: reads after its cursor, applies each message, saves
/// the cursor, and wakes on `NOTIFY` or the poll tick.
///
/// The persisted cursor belongs to the process's [`InstanceIdentity`] id, so it
/// survives recreating a consumer within one process (for example after a
/// listener change), not a process restart: a restarted pod mints a new id and
/// starts at the head (or its topic's retention watermark).
pub struct Consumer {
    bus: Bus,
    topic: String,
    handler: Arc<dyn Handler>,
    watcher: Option<Watcher>,
    poll_interval: Duration,
    prune_interval: Duration,
    read_limit: i64,
}

impl Consumer {
    /// A consumer of `topic` for `handler`, initially polling only.
    #[must_use]
    pub fn new(bus: Bus, topic: impl Into<String>, handler: Arc<dyn Handler>) -> Self {
        Self {
            bus,
            topic: topic.into(),
            handler,
            watcher: None,
            poll_interval: DEFAULT_POLL_INTERVAL,
            prune_interval: DEFAULT_PRUNE_INTERVAL,
            read_limit: DEFAULT_READ_LIMIT,
        }
    }

    /// Shares the pod's watcher for notifications; without one the consumer
    /// still receives every message on its poll interval.
    #[must_use]
    pub fn with_watcher(mut self, watcher: Watcher) -> Self {
        self.watcher = Some(watcher);
        self
    }

    /// Changes the fallback poll interval (100 ms in tests, 5 s by default).
    #[must_use]
    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    /// Changes how often the consumer prunes expired rows (60 s by default).
    #[must_use]
    pub fn with_prune_interval(mut self, prune_interval: Duration) -> Self {
        self.prune_interval = prune_interval;
        self
    }

    /// How many messages one read takes.
    #[must_use]
    pub fn with_read_limit(mut self, read_limit: i64) -> Self {
        self.read_limit = read_limit;
        self
    }

    /// Runs until `shutdown` resolves.
    ///
    /// A pod with no saved cursor starts at the current head (at least its
    /// topic's retention watermark): its caches are cold, so replaying history
    /// would only re-apply what it will read anyway. A saved cursor behind
    /// retention flushes every cache before continuing.
    ///
    /// # Errors
    /// A database or handler error; the cursor stays before the failed message.
    pub async fn run<F>(self, shutdown: F) -> Result<(), Error>
    where
        F: std::future::Future<Output = ()>,
    {
        if self.poll_interval.is_zero() {
            return Err(Error::InvalidLimit(
                "poll_interval must be positive".to_owned(),
            ));
        }
        if self.prune_interval.is_zero() {
            return Err(Error::InvalidLimit(
                "prune_interval must be positive".to_owned(),
            ));
        }
        if self.read_limit <= 0 {
            return Err(Error::InvalidLimit(
                "the bus read limit must be positive".to_owned(),
            ));
        }
        let mut shutdown = std::pin::pin!(shutdown);
        let mut cursor = if let Some(cursor) = self.bus.cursor(&self.topic).await? {
            cursor
        } else {
            let head = self
                .bus
                .max_id()
                .await?
                .max(self.bus.pruned_before(&self.topic).await?);
            self.bus.save_cursor(&self.topic, head).await?;
            head
        };
        let mut wake = self.watcher.as_ref().map(Watcher::subscribe);
        let mut ticker = tokio::time::interval(self.poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut prune_ticker = tokio::time::interval(self.prune_interval);
        prune_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first prune tick fires immediately; skip it so a start does not
        // write before serving its first loop.
        prune_ticker.tick().await;
        loop {
            tokio::select! {
                () = &mut shutdown => return Ok(()),
                _ = ticker.tick() => self.drain(&mut cursor).await?,
                () = next_wake(&mut wake) => self.drain(&mut cursor).await?,
                _ = prune_ticker.tick() => {
                    if let Err(error) = self.bus.prune().await {
                        // Pruning is housekeeping; a failure must not stop delivery.
                        tracing::warn!(%error, "the bus prune failed");
                    }
                }
            }
        }
    }

    /// Applies every readable message after `cursor`, flushing the caches once
    /// if an expired row or a pruned gap is found, and saving the cursor after
    /// each batch.
    ///
    /// A surviving live row with an id at or below the retention watermark is
    /// delivered before the cursor moves onto the watermark: mixed per-message
    /// TTLs can prune a higher id while a lower live row remains.
    async fn drain(&self, cursor: &mut i64) -> Result<(), Error> {
        let mut flushed = false;
        loop {
            let pruned = self.bus.pruned_before(&self.topic).await?;
            let messages = self
                .bus
                .pending(*cursor, &[self.topic.as_str()], self.read_limit)
                .await?;
            if messages.is_empty() {
                if pruned > *cursor {
                    if !flushed {
                        self.handler.flush().await?;
                    }
                    *cursor = pruned;
                    self.bus.save_cursor(&self.topic, *cursor).await?;
                }
                return Ok(());
            }
            for message in messages {
                let id = message.id;
                // Events up to the watermark were pruned; surviving live rows at
                // or below it still go to the handler first. A row above the
                // watermark means the gap is behind it, so flush before it.
                if pruned > *cursor && id > pruned {
                    if !flushed {
                        self.handler.flush().await?;
                        flushed = true;
                    }
                    *cursor = pruned;
                }
                if message.is_expired() {
                    if !flushed {
                        self.handler.flush().await?;
                        flushed = true;
                    }
                } else {
                    self.handler.handle(&message.into_message()).await?;
                }
                *cursor = id;
            }
            self.bus.save_cursor(&self.topic, *cursor).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Envelope;
    use super::Error;

    #[test]
    fn the_envelope_round_trips() {
        let envelope = Envelope::new("invalidate")
            .with("cache", "auth")
            .with("key", "user:1")
            .with("generation", 42_i64);
        let payload = envelope.payload().expect("payload");
        let value: serde_json::Value = serde_json::from_str(&payload).expect("json");
        assert_eq!(value["v"], 1);
        assert_eq!(value["kind"], "invalidate");
        assert_eq!(value["cache"], "auth");
        assert_eq!(value["generation"], 42);
        assert_eq!(Envelope::parse(&payload).expect("parse"), envelope);
        assert!(matches!(
            Envelope::parse("not json"),
            Err(Error::Envelope(_))
        ));
    }

    #[test]
    fn an_envelope_of_another_version_is_refused() {
        let error = Envelope::parse(r#"{"v":2,"kind":"invalidate"}"#).expect_err("v2");
        assert!(
            matches!(
                error,
                Error::UnsupportedVersion {
                    found: 2,
                    expected: 1
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn reserved_envelope_fields_cannot_be_overridden() {
        let envelope = Envelope::new("invalidate")
            .with("v", 99_u64)
            .with("kind", "other")
            .with("key", "k");
        let value: serde_json::Value =
            serde_json::from_str(&envelope.payload().expect("payload")).expect("json");
        assert_eq!(value["v"], 1);
        assert_eq!(value["kind"], "invalidate");
        assert_eq!(value["key"], "k");
    }
}
