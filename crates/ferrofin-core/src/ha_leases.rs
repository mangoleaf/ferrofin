//! A held HA lease: the row in `FerrofinLeases` plus its renewal.
//!
//! One pod at a time holds a named lease (a scheduled task's run, a sweep, the
//! SyncPlay write lock). Acquiring bumps a monotonic fencing token; a holder
//! that lost its lease (expiry, another pod) fails its renew, and every fenced
//! write checks the token in its own transaction before touching protected rows
//! (I3, `docs/investigations/postgres-ha-state-design.md` section 4.7).
//!
//! Acquire, renew and release are the database's statements, so the deadlines
//! are on the database clock and valid on every pod (HA-15). Without a cluster
//! database (SQLite, unit tests) nothing here runs and the caller keeps its
//! single-process behaviour.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ferrofin_db::Database;
use ferrofin_db::cluster_leases::{self, DEFAULT_TTL_MS};
use ferrofin_db::sql::Conn;
use ferrofin_traits::error::ServiceError;

/// How often a held lease renews: a third of its lifetime, so two renewals can
/// fail before it expires.
#[must_use]
pub fn renew_every(ttl_ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ttl_ms / 3).unwrap_or(1).max(1))
}

/// A lease this process holds.
pub struct HeldLease {
    db: Database,
    name: String,
    owner: String,
    token: i64,
    ttl_ms: i64,
    /// Set when a renewal found the lease gone: the work must stop.
    lost: Arc<AtomicBool>,
    renewal: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for HeldLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldLease")
            .field("name", &self.name)
            .field("token", &self.token)
            .field("lost", &self.lost.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl HeldLease {
    /// Takes `name` for `owner` with the default TTL, or `None` when another
    /// pod holds an unexpired lease.
    ///
    /// # Errors
    /// A database error.
    pub async fn acquire(
        db: &Database,
        name: &str,
        owner: &str,
    ) -> Result<Option<Self>, ServiceError> {
        Self::acquire_with_ttl(db, name, owner, DEFAULT_TTL_MS).await
    }

    /// Takes `name` for `owner` for `ttl_ms`, or `None` when it is held.
    ///
    /// # Errors
    /// A database error.
    pub async fn acquire_with_ttl(
        db: &Database,
        name: &str,
        owner: &str,
        ttl_ms: i64,
    ) -> Result<Option<Self>, ServiceError> {
        let mut connection = db
            .writer()
            .acquire()
            .await
            .map_err(|err| ServiceError::backend(format!("lease {name}: {err}")))?;
        let token = cluster_leases::acquire(
            &mut connection,
            name,
            owner,
            ttl_ms,
            Some(&format!("pid {}", std::process::id())),
        )
        .await
        .map_err(|err| ServiceError::backend(format!("lease {name}: {err}")))?;
        Ok(token.map(|token| Self {
            db: db.clone(),
            name: name.to_owned(),
            owner: owner.to_owned(),
            token,
            ttl_ms,
            lost: Arc::new(AtomicBool::new(false)),
            renewal: None,
        }))
    }

    /// Takes `name` for `owner` for `ttl_ms`, polling until it is free or
    /// `timeout` passes: a mutual-exclusion lock between pods (and between this
    /// process's own operations), not a leader election.
    ///
    /// # Errors
    /// A database error.
    pub async fn acquire_waiting(
        db: &Database,
        name: &str,
        owner: &str,
        ttl_ms: i64,
        timeout: std::time::Duration,
    ) -> Result<Option<Self>, ServiceError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(lease) = Self::acquire_with_ttl(db, name, owner, ttl_ms).await? {
                return Ok(Some(lease));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// The fencing token this holder was given.
    #[must_use]
    pub fn token(&self) -> i64 {
        self.token
    }

    /// The lease name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether a renewal found the lease lost.
    #[must_use]
    pub fn lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Whether `(owner, token)` still holds an unexpired lease, checked in the
    /// caller's transaction before a protected write (I3).
    ///
    /// # Errors
    /// A database error.
    pub async fn still_owned(&self, exec: &mut Conn<'_>) -> Result<bool, ServiceError> {
        cluster_leases::still_owned(exec, &self.name, &self.owner, self.token)
            .await
            .map_err(|err| ServiceError::backend(format!("lease {}: {err}", self.name)))
    }

    /// Starts renewing in the background; a failed renew marks the lease lost.
    pub fn start_renewal(&mut self) {
        if self.renewal.is_some() {
            return;
        }
        let db = self.db.clone();
        let name = self.name.clone();
        let owner = self.owner.clone();
        let token = self.token;
        let ttl_ms = self.ttl_ms;
        let lost = Arc::clone(&self.lost);
        self.renewal = Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(renew_every(ttl_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let renewed = match db.writer().acquire().await {
                    Ok(mut connection) => {
                        cluster_leases::renew(&mut connection, &name, &owner, token, ttl_ms).await
                    }
                    Err(err) => {
                        tracing::warn!(lease = %name, %err, "lease renew: no connection");
                        continue;
                    }
                };
                match renewed {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(lease = %name, token, "lease lost; stopping its work");
                        lost.store(true, Ordering::Release);
                        return;
                    }
                    Err(err) => {
                        tracing::warn!(lease = %name, %err, "lease renew failed");
                    }
                }
            }
        }));
    }

    /// Releases the lease (and stops renewing). Best effort: an expired lease is
    /// already free.
    pub async fn release(&mut self) {
        if let Some(renewal) = self.renewal.take() {
            renewal.abort();
        }
        let Ok(mut connection) = self.db.writer().acquire().await else {
            return;
        };
        if let Err(err) =
            cluster_leases::release(&mut connection, &self.name, &self.owner, self.token).await
        {
            tracing::warn!(lease = %self.name, %err, "lease release failed");
        }
    }
}

impl Drop for HeldLease {
    fn drop(&mut self) {
        if let Some(renewal) = self.renewal.take() {
            renewal.abort();
        }
    }
}

/// Keeps a process's lease owner id stable across its managers.
#[must_use]
pub fn instance_id() -> String {
    use std::sync::OnceLock;
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string()).clone()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ferrofin_db::cluster_leases::{self, DEFAULT_TTL_MS};
    use ferrofin_db::cluster_sessions;
    use ferrofin_db::sql;
    use ferrofin_db::test_support::postgres::TestServer;

    use super::*;

    /// The environment variable that turns this test binary into a pod.
    const POD_MODE: &str = "FERROFIN_HA_POD";

    /// The name the harness gives HA-14's test, for spawning a pod process.
    fn test_name() -> String {
        let module = module_path!();
        format!(
            "{}::ha_14_kill_9_after_lease_acquire_keeps_no_split_brain",
            module.split_once("::").map_or(module, |(_, rest)| rest)
        )
    }

    /// Spawns this test binary as one pod process on the test database.
    fn spawn_pod(
        settings: &ferrofin_db::postgres::PostgresSettings,
        mode: &str,
    ) -> std::process::Child {
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("the test binary"));
        command
            .arg("--exact")
            .arg(test_name())
            .arg("--nocapture")
            .env(POD_MODE, mode)
            .env("FERROFIN_HA_HOST", &settings.host)
            .env(
                "FERROFIN_HA_PORT",
                settings.port.unwrap_or(5432).to_string(),
            )
            .env("FERROFIN_HA_USER", &settings.user)
            .env("FERROFIN_HA_DB", &settings.name)
            .env(
                "FERROFIN_HA_PASS",
                settings
                    .password
                    .as_ref()
                    .map_or("", ferrofin_model::secret::Secret::expose),
            );
        command.spawn().expect("spawn a pod process")
    }

    /// What a pod process does.
    async fn run_pod(mode: &str) {
        let mut settings = ferrofin_db::postgres::PostgresSettings {
            host: std::env::var("FERROFIN_HA_HOST").expect("pod host"),
            port: Some(
                std::env::var("FERROFIN_HA_PORT")
                    .expect("pod port")
                    .parse()
                    .expect("port"),
            ),
            user: std::env::var("FERROFIN_HA_USER").expect("pod user"),
            name: std::env::var("FERROFIN_HA_DB").expect("pod database"),
            password: None,
            ssl_mode: None,
            ssl_root_cert: None,
        };
        let password = std::env::var("FERROFIN_HA_PASS").unwrap_or_default();
        if !password.is_empty() {
            settings.password = Some(ferrofin_model::secret::Secret::new(password));
        }
        let db = Database::connect_postgres(&settings, Some(2), Some(128))
            .await
            .expect("pod database");
        match mode {
            // Pod A takes the lease, then parks until the parent SIGKILLs it.
            "hold" => {
                let _lease = HeldLease::acquire(&db, "ha:14", "pod-a")
                    .await
                    .expect("acquire")
                    .expect("the pod takes the lease");
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            other => panic!("unknown pod mode {other}"),
        }
    }

    /// Expires `name`'s lease on the database clock, as a TTL would.
    async fn expire(db: &Database, name: &str) {
        let mut connection = db.writer().acquire().await.expect("acquire");
        let now = cluster_sessions::database_now_ms(&mut connection)
            .await
            .expect("database clock");
        sql::query(r#"UPDATE "FerrofinLeases" SET "ExpiresAtMs" = ?1 WHERE "Name" = ?2"#)
            .bind(now - 1)
            .bind(name)
            .execute(&mut connection)
            .await
            .expect("expire");
    }

    /// `HA-14`: a pod killed right after acquiring holds no durable claim; once
    /// its lease expires another pod takes over with a higher fence, and the
    /// zombie's renew and release match nothing.
    #[tokio::test]
    async fn ha_14_kill_9_after_lease_acquire_keeps_no_split_brain() {
        if let Ok(mode) = std::env::var(POD_MODE) {
            run_pod(&mode).await;
            return;
        }
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db = test.open().await;

        // Pod A is a real process; wait for its lease row by polling.
        let mut pod = spawn_pod(&test.settings, "hold");
        let first = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let mut connection = db.writer().acquire().await.expect("acquire");
                let lease = cluster_leases::read(&mut connection, "ha:14")
                    .await
                    .expect("read");
                drop(connection);
                if let Some(lease) = lease
                    && lease.owner_instance_id.as_deref() == Some("pod-a")
                {
                    return lease.fencing_token;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pod acquired the lease");

        // SIGKILL: no shutdown path, no release.
        pod.kill().expect("kill the pod");
        pod.wait().expect("reap the pod");
        assert!(
            HeldLease::acquire(&db, "ha:14", "pod-b")
                .await
                .expect("acquire")
                .is_none(),
            "an unexpired lease stays with its dead owner"
        );

        // Inject expiry on the database clock, as the TTL would.
        expire(&db, "ha:14").await;

        let second = HeldLease::acquire(&db, "ha:14", "pod-b")
            .await
            .expect("acquire")
            .expect("the survivor takes over");
        assert!(second.token() > first, "the takeover bumps the fence");

        // The killed pod's token is spent: its renew and release match nothing.
        let mut connection = db.writer().acquire().await.expect("acquire");
        assert!(
            !cluster_leases::renew(&mut connection, "ha:14", "pod-a", first, DEFAULT_TTL_MS)
                .await
                .expect("renew"),
            "the zombie cannot renew"
        );
        assert!(
            !cluster_leases::release(&mut connection, "ha:14", "pod-a", first)
                .await
                .expect("release"),
            "the zombie cannot release the new owner's lease"
        );
        drop(connection);
    }

    /// `HA-15`: a lease's expiry is the database clock. A live row is not
    /// acquirable, an injected past expiry is, and the old holder is fenced out.
    #[tokio::test]
    async fn ha_15_lease_expiry_uses_the_database_clock() {
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db_a = test.open().await;
        let db_b = test.open().await;
        let first = HeldLease::acquire(&db_a, "ha:15", "pod-a")
            .await
            .expect("acquire")
            .expect("pod A takes it");
        assert!(
            HeldLease::acquire(&db_b, "ha:15", "pod-b")
                .await
                .expect("acquire")
                .is_none(),
            "a live lease is not acquirable"
        );

        // A past expiry on the database clock frees it.
        expire(&db_a, "ha:15").await;
        let second = HeldLease::acquire(&db_b, "ha:15", "pod-b")
            .await
            .expect("acquire")
            .expect("the expired lease is acquirable");
        assert!(second.token() > first.token(), "the fence only grows");

        let mut connection = db_a.writer().acquire().await.expect("acquire");
        assert!(
            !first.still_owned(&mut connection).await.expect("check"),
            "the old holder is fenced out"
        );
        assert!(second.still_owned(&mut connection).await.expect("check"));
    }
}
