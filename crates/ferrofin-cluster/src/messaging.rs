//! The durable cross-pod bus: an outbox table, with `LISTEN`/`NOTIFY` as a
//! wake-up.
//!
//! The table is the source of truth and the notification is a hint carrying
//! only a message id (`HA-02`, section 3 of the design). So the 8000-byte
//! `NOTIFY` limit never applies, and a lost notification only delays delivery
//! until the next poll: a pod that was restarting or disconnected misses the
//! hint, never the message. Consumers are at-least-once and their handlers must
//! be idempotent.

use std::sync::Arc;
use std::time::Duration;

pub use ferrofin_db::cluster::BusMessage;
use ferrofin_db::cluster::{self, Listener};
use ferrofin_db::sql::Conn;
use ferrofin_db::{Database, DbError};

/// The default cap on one payload: a body over it is refused and the caller
/// publishes a "changed" hint instead.
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 256 * 1024;
/// How long a message stays on the bus by default.
pub const DEFAULT_RETENTION_MS: i64 = 60 * 60 * 1000;
/// The fallback poll interval when no notification arrives.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// How many messages one read takes.
pub const DEFAULT_READ_LIMIT: i64 = 256;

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
    /// The notification listener failed.
    #[error("the bus listener failed: {0}")]
    Listener(DbError),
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

    /// Adds one field.
    #[must_use]
    pub fn with(mut self, name: &str, value: impl Into<serde_json::Value>) -> Self {
        self.body.insert(name.to_owned(), value.into());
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
    /// The payload is not JSON, or not an envelope.
    pub fn parse(payload: &str) -> Result<Self, Error> {
        Ok(serde_json::from_str(payload)?)
    }
}

/// Refuses a payload over `max` bytes.
fn check_size(payload: &str, max: usize) -> Result<(), Error> {
    if payload.len() > max {
        return Err(Error::PayloadTooLarge {
            bytes: payload.len(),
            max,
        });
    }
    Ok(())
}

/// Publishes one message through `conn`, inside the caller's transaction, with
/// the default cap. On PostgreSQL this also raises the channel notification in
/// the same transaction.
///
/// # Errors
/// The payload is over the cap, or a database error.
pub async fn publish(
    conn: &mut Conn<'_>,
    topic: &str,
    key: Option<&str>,
    payload: &str,
    ttl_ms: i64,
) -> Result<i64, Error> {
    check_size(payload, DEFAULT_MAX_PAYLOAD_BYTES)?;
    Ok(cluster::publish(conn, topic, key, payload, ttl_ms).await?)
}

/// A handle on the bus for one pod.
#[derive(Debug, Clone)]
pub struct Bus {
    db: Database,
    instance_id: String,
    max_payload_bytes: usize,
    retention_ms: i64,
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
        }
    }

    /// Changes the payload cap and the retention.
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

    /// Publishes one message in its own transaction and returns its id.
    ///
    /// # Errors
    /// The payload is over the cap, or a database error.
    pub async fn publish(
        &self,
        topic: &str,
        key: Option<&str>,
        payload: &str,
    ) -> Result<i64, Error> {
        check_size(payload, self.max_payload_bytes)?;
        let mut transaction = self
            .db
            .writer()
            .begin_write()
            .await
            .map_err(DbError::from)?;
        let id = cluster::publish(&mut transaction, topic, key, payload, self.retention_ms).await?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok(id)
    }

    /// The unexpired messages after `after_id`, oldest first, `topics` empty
    /// meaning every topic.
    ///
    /// # Errors
    /// A database error.
    pub async fn read(
        &self,
        after_id: i64,
        topics: &[&str],
        limit: i64,
    ) -> Result<Vec<BusMessage>, Error> {
        let mut connection = self.db.pool().acquire().await.map_err(DbError::from)?;
        Ok(cluster::read_since(&mut connection, after_id, topics, limit).await?)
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

    /// Deletes the expired messages; every pod may run it.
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

    /// Opens the notification listener on a PostgreSQL connection it holds until
    /// dropped (one per pod, as the design budgets), or `None` on SQLite, where
    /// there is no `LISTEN`.
    async fn listener(&self) -> Result<Option<Listener>, Error> {
        Ok(Listener::connect(&self.db).await?)
    }
}

/// Waits for the next notification, or forever when there is no listener.
async fn next_notification(listener: &mut Option<Listener>) -> Result<(), Error> {
    match listener {
        Some(listener) => listener.recv().await.map(drop).map_err(Error::Listener),
        None => std::future::pending().await,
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
pub struct Consumer {
    bus: Bus,
    topic: String,
    handler: Arc<dyn Handler>,
    poll_interval: Duration,
    read_limit: i64,
}

impl Consumer {
    /// A consumer of `topic` for `handler`.
    #[must_use]
    pub fn new(bus: Bus, topic: impl Into<String>, handler: Arc<dyn Handler>) -> Self {
        Self {
            bus,
            topic: topic.into(),
            handler,
            poll_interval: DEFAULT_POLL_INTERVAL,
            read_limit: DEFAULT_READ_LIMIT,
        }
    }

    /// Changes the fallback poll interval (100 ms in tests, 5 s by default).
    #[must_use]
    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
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
    /// A pod with no saved cursor starts at the current head: its caches are
    /// cold, so replaying history would only re-apply what it will read anyway.
    ///
    /// # Errors
    /// A database or handler error; the cursor stays before the failed message.
    pub async fn run<F>(self, shutdown: F) -> Result<(), Error>
    where
        F: std::future::Future<Output = ()>,
    {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut cursor = if let Some(cursor) = self.bus.cursor(&self.topic).await? {
            cursor
        } else {
            let head = self.bus.max_id().await?;
            self.bus.save_cursor(&self.topic, head).await?;
            head
        };
        if let Some(oldest) = self.bus.min_id().await?
            && cursor < oldest - 1
        {
            tracing::info!(
                topic = self.topic,
                cursor,
                oldest,
                "the bus cursor is behind retention; flushing every cache"
            );
            self.handler.flush().await?;
            cursor = oldest - 1;
        }
        let mut listener = self.bus.listener().await?;
        let mut ticker = tokio::time::interval(self.poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = &mut shutdown => return Ok(()),
                _ = ticker.tick() => {}
                wake = next_notification(&mut listener) => {
                    if let Err(error) = wake {
                        // The table is the truth: a dead LISTEN connection only
                        // costs latency, so fall back to the poll tick.
                        tracing::warn!(%error, "the bus listener failed; polling instead");
                        listener = None;
                    }
                }
            }
            self.drain(&mut cursor).await?;
            self.bus.prune().await?;
        }
    }

    /// Applies every readable message after `cursor`, saving the cursor after
    /// each batch.
    async fn drain(&self, cursor: &mut i64) -> Result<(), Error> {
        loop {
            let topic = self.topic.as_str();
            let messages = self.bus.read(*cursor, &[topic], self.read_limit).await?;
            if messages.is_empty() {
                return Ok(());
            }
            for message in &messages {
                self.handler.handle(message).await?;
                *cursor = message.id;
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
        assert_eq!(
            payload,
            r#"{"v":1,"kind":"invalidate","cache":"auth","generation":42,"key":"user:1"}"#
        );
        assert_eq!(Envelope::parse(&payload).expect("parse"), envelope);
        assert!(matches!(
            Envelope::parse("not json"),
            Err(Error::Envelope(_))
        ));
    }
}
