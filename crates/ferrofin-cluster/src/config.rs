//! The per-key configuration write lock.
//!
//! Configuration documents live in files on the shared data volume, so two
//! pods writing at once can lose one write. A write now takes a row lock on the
//! document's key in `FerrofinConfigVersions` for the whole
//! read-validate-write-publish sequence (`HA-09`): the lock is a row, so a crash
//! releases it with the connection, and different keys are different rows and
//! never block each other. The version is bumped in the same transaction, and
//! on PostgreSQL a `config` invalidation is published on the bus so every pod
//! reloads its snapshot.
//!
//! The transaction runs on the database's dedicated configuration pool, not the
//! single writer connection, so a held key never blocks unrelated writes on this
//! pod. On SQLite the existing process-wide configuration lock remains in charge
//! of the file write; the single writer connection already serialises the
//! transactions, so the key row is only the version.

use ferrofin_db::Database;
use ferrofin_db::cluster::KeyWriteTransaction;
use ferrofin_db::sql::Backend;

use crate::ClusterError;
use crate::messaging;

/// One held configuration write: the transaction owns the key's row lock until
/// it is committed or rolled back.
#[derive(Debug)]
pub struct KeyWrite {
    key: String,
    version: i64,
    transaction: KeyWriteTransaction,
}

impl KeyWrite {
    /// Starts a write of `key`: creates its version row and locks it. Waits
    /// while another pod holds it.
    ///
    /// # Errors
    /// A database error.
    pub async fn begin(db: &Database, key: &str) -> Result<Self, ClusterError> {
        let mut transaction = db.begin_key_write().await?;
        transaction.ensure_config_version(key).await?;
        let version = transaction.lock_config_version(key).await?;
        Ok(Self {
            key: key.to_owned(),
            version,
            transaction,
        })
    }

    /// The version read under the lock.
    #[must_use]
    pub fn version(&self) -> i64 {
        self.version
    }

    /// The key this write holds.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Bumps the version, publishes the invalidation on PostgreSQL, and
    /// commits. Returns the new version.
    ///
    /// # Errors
    /// A database error; the transaction is then left to roll back.
    pub async fn commit(mut self, updated_by: Option<&str>) -> Result<i64, ClusterError> {
        let version = self
            .transaction
            .bump_config_version(&self.key, updated_by)
            .await?;
        if self.transaction.backend() == Backend::Postgres {
            let payload = messaging::Envelope::new("invalidate")
                .with("cache", "config")
                .with("key", self.key.clone())
                .with("generation", version)
                .payload()?;
            self.transaction
                .publish(
                    messaging::DEFAULT_MAX_PAYLOAD_BYTES,
                    "config",
                    Some(&self.key),
                    &payload,
                    messaging::DEFAULT_RETENTION_MS,
                )
                .await?;
        }
        self.transaction.commit().await?;
        Ok(version)
    }

    /// Releases the key without changing anything.
    ///
    /// # Errors
    /// A database error.
    pub async fn rollback(self) -> Result<(), ClusterError> {
        self.transaction.rollback().await?;
        Ok(())
    }
}
