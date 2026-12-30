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
//! On SQLite the existing process-wide configuration lock remains in charge of
//! the file write; the single writer connection already serialises the
//! transactions, so the key row is only the version.

use ferrofin_db::sql::{Backend, Conn, Tx};
use ferrofin_db::{Database, DbError, cluster};

use crate::ClusterError;
use crate::messaging;

/// One held configuration write: the transaction owns the key's row lock until
/// it is committed or rolled back.
#[derive(Debug)]
pub struct KeyWrite {
    key: String,
    version: i64,
    transaction: Tx<'static>,
}

impl KeyWrite {
    /// Starts a write of `key`: creates its version row and locks it. Waits
    /// while another pod holds it.
    ///
    /// # Errors
    /// A database error.
    pub async fn begin(db: &Database, key: &str) -> Result<Self, ClusterError> {
        let mut transaction = db
            .writer()
            .begin_row_locked()
            .await
            .map_err(DbError::from)?;
        cluster::ensure_config_version(&mut transaction, key).await?;
        let version = cluster::lock_config_version(&mut transaction, key).await?;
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

    /// The transaction the document write goes through.
    pub fn transaction(&mut self) -> &mut Tx<'static> {
        &mut self.transaction
    }

    /// The connection of the held transaction, for statements the document write runs.
    pub fn connection(&mut self) -> &mut Conn<'static> {
        &mut self.transaction
    }

    /// Bumps the version, publishes the invalidation on PostgreSQL, and
    /// commits. Returns the new version.
    ///
    /// # Errors
    /// A database error; the transaction is then left to roll back.
    pub async fn commit(mut self, updated_by: Option<&str>) -> Result<i64, ClusterError> {
        let version =
            cluster::bump_config_version(&mut self.transaction, &self.key, updated_by).await?;
        if self.transaction.backend() == Backend::Postgres {
            let payload = messaging::Envelope::new("invalidate")
                .with("cache", "config")
                .with("key", self.key.clone())
                .with("generation", version)
                .payload()?;
            cluster::publish(
                &mut self.transaction,
                "config",
                Some(&self.key),
                &payload,
                messaging::DEFAULT_RETENTION_MS,
            )
            .await?;
        }
        self.transaction.commit().await.map_err(DbError::from)?;
        Ok(version)
    }

    /// Releases the key without changing anything.
    ///
    /// # Errors
    /// A database error.
    pub async fn rollback(self) -> Result<(), ClusterError> {
        self.transaction.rollback().await.map_err(DbError::from)?;
        Ok(())
    }
}
