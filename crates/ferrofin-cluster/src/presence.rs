//! Pod presence: who is in the cluster, in which role.
//!
//! A row in `FerrofinInstances` is presence, not ownership (leases decide
//! that). Each pod registers itself, heartbeats, and is presumed gone once its
//! deadline passes - all on the database clock, so a pod with a skewed clock is
//! neither kept alive nor evicted by it (`HA-10`, `HA-15`). Readiness and the
//! drain code use it to tell "pod gone" from "pod paused", and the rolling
//! update observes it.

use std::sync::RwLock;
use std::time::Duration;

use ferrofin_db::cluster::{self, InstanceRow};
use ferrofin_db::{Database, DbError};

use crate::ClusterError;

/// How long a pod's presence lasts without a heartbeat.
pub const DEFAULT_TTL: Duration = Duration::from_secs(30);
/// How often a pod heartbeats.
pub const DEFAULT_HEARTBEAT_EVERY: Duration = Duration::from_secs(10);

/// The lifecycle role of a pod (`Starting -> Serving -> Draining`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceRole {
    /// Booting, not ready to serve.
    Starting,
    /// Serving requests.
    Serving,
    /// Shutting down; no new work.
    Draining,
}

impl InstanceRole {
    /// The value stored in `FerrofinInstances.Role`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Serving => "serving",
            Self::Draining => "draining",
        }
    }
}

/// Who this process is: a random id per process, the pod name and the version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceIdentity {
    /// The random id, the key of every row this pod owns.
    pub id: String,
    /// `HOSTNAME`, when set.
    pub pod_name: Option<String>,
    /// The service version.
    pub version: String,
}

impl InstanceIdentity {
    /// A fresh identity, with a new random id and `HOSTNAME` if the environment
    /// has one.
    #[must_use]
    pub fn new(version: impl Into<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            pod_name: std::env::var("HOSTNAME").ok(),
            version: version.into(),
        }
    }
}

/// This pod's presence row and role.
#[derive(Debug)]
pub struct InstanceRegistry {
    db: Database,
    identity: InstanceIdentity,
    role: RwLock<InstanceRole>,
    ttl_ms: i64,
    /// What this pod can transcode with and its slot caps, as the row stores
    /// them (`Capabilities` is the JSON form of the traits'
    /// `TranscodeCapabilities`). `None` leaves the column defaults.
    capabilities: Option<(String, i64, i64)>,
}

impl InstanceRegistry {
    /// A registry for `identity`, starting in [`InstanceRole::Starting`].
    #[must_use]
    pub fn new(db: Database, identity: InstanceIdentity) -> Self {
        Self {
            db,
            identity,
            role: RwLock::new(InstanceRole::Starting),
            ttl_ms: i64::try_from(DEFAULT_TTL.as_millis()).unwrap_or(i64::MAX),
            capabilities: None,
        }
    }

    /// Changes the presence TTL.
    #[must_use]
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        self
    }

    /// Records what this pod can transcode with and its slot caps: the JSON
    /// form of the media-encoding traits' `TranscodeCapabilities`, the maximum
    /// concurrent transcodes, and the hardware subset (`0` = no separate cap).
    /// Written once, by [`Self::register`], and never changed by a heartbeat.
    #[must_use]
    pub fn with_capabilities(
        mut self,
        capabilities: String,
        max_jobs: i64,
        max_hw_jobs: i64,
    ) -> Self {
        self.capabilities = Some((capabilities, max_jobs, max_hw_jobs));
        self
    }

    /// This pod's id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.identity.id
    }

    /// The identity this registry writes.
    #[must_use]
    pub fn identity(&self) -> &InstanceIdentity {
        &self.identity
    }

    /// The local role, held for the readiness check.
    #[must_use]
    pub fn role(&self) -> InstanceRole {
        *self
            .role
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sets the local role and returns it.
    pub fn set_role(&self, role: InstanceRole) -> InstanceRole {
        *self
            .role
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = role;
        role
    }

    /// Writes (or refreshes) this pod's presence row, with its current role.
    ///
    /// # Errors
    /// A database error.
    pub async fn register(&self) -> Result<(), ClusterError> {
        let mut transaction = self
            .db
            .writer()
            .begin_write()
            .await
            .map_err(DbError::from)?;
        cluster::register_instance(
            &mut transaction,
            &self.identity.id,
            self.identity.pod_name.as_deref(),
            &self.identity.version,
            self.role().as_str(),
            self.ttl_ms,
        )
        .await?;
        if let Some((capabilities, max_jobs, max_hw_jobs)) = &self.capabilities {
            cluster::set_instance_capabilities(
                &mut transaction,
                &self.identity.id,
                capabilities,
                *max_jobs,
                *max_hw_jobs,
            )
            .await?;
        }
        transaction.commit().await.map_err(DbError::from)?;
        Ok(())
    }

    /// Refreshes the heartbeat and role; zero rows means the row is gone.
    ///
    /// # Errors
    /// A database error.
    pub async fn heartbeat(&self) -> Result<u64, ClusterError> {
        let mut transaction = self
            .db
            .writer()
            .begin_write()
            .await
            .map_err(DbError::from)?;
        let changed = cluster::heartbeat_instance(
            &mut transaction,
            &self.identity.id,
            self.role().as_str(),
            self.ttl_ms,
        )
        .await?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok(changed)
    }

    /// Removes this pod's presence row and saved bus cursors on a clean
    /// shutdown.
    ///
    /// # Errors
    /// A database error.
    pub async fn deregister(&self) -> Result<u64, ClusterError> {
        let mut transaction = self
            .db
            .writer()
            .begin_write()
            .await
            .map_err(DbError::from)?;
        cluster::remove_cursors(&mut transaction, &self.identity.id).await?;
        let removed = cluster::remove_instance(&mut transaction, &self.identity.id).await?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok(removed)
    }

    /// The pods whose presence has not expired.
    ///
    /// # Errors
    /// A database error.
    pub async fn live(&self) -> Result<Vec<InstanceRow>, ClusterError> {
        let mut connection = self.db.pool().acquire().await.map_err(DbError::from)?;
        Ok(cluster::live_instances(&mut connection).await?)
    }

    /// Deletes expired presence rows.
    ///
    /// # Errors
    /// A database error.
    pub async fn prune(&self) -> Result<u64, ClusterError> {
        let mut transaction = self
            .db
            .writer()
            .begin_write()
            .await
            .map_err(DbError::from)?;
        let deleted = cluster::prune_instances(&mut transaction).await?;
        transaction.commit().await.map_err(DbError::from)?;
        Ok(deleted)
    }

    /// Heartbeats every `every` until `shutdown` resolves, pruning expired rows
    /// as it goes.
    ///
    /// A transient database error is logged and retried at the next tick: a
    /// presence task that died would let the pod's rows expire while it still
    /// serves. A heartbeat that finds no row re-registers this pod.
    ///
    /// # Errors
    /// Only an invalid interval (zero) is refused up front; database errors are
    /// logged and retried.
    pub async fn run_heartbeat<F>(&self, every: Duration, shutdown: F) -> Result<(), ClusterError>
    where
        F: std::future::Future<Output = ()>,
    {
        if every.is_zero() {
            return Err(ClusterError::InvalidParameter(
                "the heartbeat interval must be positive".to_owned(),
            ));
        }
        let mut shutdown = std::pin::pin!(shutdown);
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = &mut shutdown => return Ok(()),
                _ = ticker.tick() => {
                    match self.heartbeat().await {
                        Ok(0) => {
                            if let Err(error) = self.register().await {
                                tracing::warn!(%error, "re-registering the pod presence failed");
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(%error, "the pod presence heartbeat failed");
                        }
                    }
                    if let Err(error) = self.prune().await {
                        tracing::warn!(%error, "pruning expired pod presence failed");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::InstanceRole;

    #[test]
    fn roles_are_their_stored_names() {
        assert_eq!(InstanceRole::Starting.as_str(), "starting");
        assert_eq!(InstanceRole::Serving.as_str(), "serving");
        assert_eq!(InstanceRole::Draining.as_str(), "draining");
    }
}
