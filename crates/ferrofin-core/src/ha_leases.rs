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

/// The lifetime of a short operation lease (the SyncPlay/Quick Connect write
/// locks): long enough to cover a busy operation, short enough that a crashed
/// holder blocks peers for seconds rather than a minute. Held leases renew it.
pub const OPERATION_TTL_MS: i64 = 15_000;

/// Tracks whether a claim's last successful heartbeat is still inside its TTL:
/// a heartbeat error does not stop the work until the TTL has passed without
/// any success (fail closed after an outage longer than the lease).
#[derive(Debug, Clone, Copy)]
pub struct HeartbeatDeadline {
    last_ok: tokio::time::Instant,
    ttl: Duration,
}

impl HeartbeatDeadline {
    /// Starts at now, with `ttl_ms` lifetime.
    #[must_use]
    pub fn new(ttl_ms: i64) -> Self {
        Self {
            last_ok: tokio::time::Instant::now(),
            ttl: Duration::from_millis(u64::try_from(ttl_ms).unwrap_or(0)),
        }
    }

    /// A heartbeat succeeded (or the claim was newly acquired).
    pub fn mark_ok(&mut self) {
        self.last_ok = tokio::time::Instant::now();
    }

    /// Whether the TTL has elapsed since the last success.
    #[must_use]
    pub fn expired(&self) -> bool {
        self.last_ok.elapsed() >= self.ttl
    }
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
    /// Wakes a running task when the lease is lost.
    lost_notify: Arc<tokio::sync::Notify>,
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
        // A lease row is its own lock: a row-locked transaction on the
        // coordination pool never waits for the database-wide writer lock, so
        // a long scan or migration cannot stop a lease from being taken.
        let mut transaction = db
            .begin_coordination_write()
            .await
            .map_err(|err| ServiceError::backend(format!("lease {name}: {err}")))?;
        let token = cluster_leases::acquire(
            &mut transaction,
            name,
            owner,
            ttl_ms,
            Some(&format!("pid {}", std::process::id())),
        )
        .await
        .map_err(|err| ServiceError::backend(format!("lease {name}: {err}")))?;
        transaction
            .commit()
            .await
            .map_err(|err| ServiceError::backend(format!("lease {name}: {err}")))?;
        Ok(token.map(|token| Self {
            db: db.clone(),
            name: name.to_owned(),
            owner: owner.to_owned(),
            token,
            ttl_ms,
            lost: Arc::new(AtomicBool::new(false)),
            lost_notify: Arc::new(tokio::sync::Notify::new()),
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

    /// Resolves once the lease has been lost (or immediately if it already is).
    pub async fn wait_lost(&self) {
        let notified = self.lost_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.lost() {
            return;
        }
        notified.await;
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
        let lost_notify = Arc::clone(&self.lost_notify);
        self.renewal = Some(tokio::spawn(async move {
            let mut deadline = HeartbeatDeadline::new(ttl_ms);
            let mut ticker = tokio::time::interval(renew_every(ttl_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let renewed = renew_lease(&db, &name, &owner, token, ttl_ms).await;
                match renewed {
                    Ok(true) => deadline.mark_ok(),
                    Ok(false) => {
                        tracing::warn!(lease = %name, token, "lease lost; stopping its work");
                        lost.store(true, Ordering::Release);
                        lost_notify.notify_waiters();
                        return;
                    }
                    Err(err) => {
                        tracing::warn!(lease = %name, %err, "lease renew failed");
                        if deadline.expired() {
                            tracing::warn!(
                                lease = %name,
                                token,
                                "lease renew unavailable past its TTL; stopping its work"
                            );
                            lost.store(true, Ordering::Release);
                            lost_notify.notify_waiters();
                            return;
                        }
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
        let released = async {
            let mut transaction = self.db.begin_coordination_write().await?;
            let released =
                cluster_leases::release(&mut transaction, &self.name, &self.owner, self.token)
                    .await?;
            transaction.commit().await?;
            Ok::<bool, ferrofin_db::DbError>(released)
        }
        .await;
        if let Err(err) = released {
            tracing::warn!(lease = %self.name, %err, "lease release failed");
        }
    }
}

/// Renews `name` in a row-locked transaction on the dedicated coordination
/// pool, so a long writer transaction holding the database-wide writer lock
/// cannot block the heartbeat past its TTL.
async fn renew_lease(
    db: &Database,
    name: &str,
    owner: &str,
    token: i64,
    ttl_ms: i64,
) -> ferrofin_db::Result<bool> {
    let mut transaction = db.begin_coordination_write().await?;
    let renewed = cluster_leases::renew(&mut transaction, name, owner, token, ttl_ms).await?;
    transaction.commit().await?;
    Ok(renewed)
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
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    use ferrofin_db::cluster_leases::{self, DEFAULT_TTL_MS};
    use ferrofin_db::cluster_scan_requests::{self, ScanRequestRecord};
    use ferrofin_db::cluster_transcodes::{self, PublishOutcome, TranscodeJob};
    use ferrofin_db::test_support::postgres::TestServer;
    use ferrofin_db::test_support::test_db;

    use super::*;

    /// The environment variable that turns this test binary into a pod.
    const POD_MODE: &str = "FERROFIN_HA_POD";

    /// Kills and reaps the child on every exit, including a failed assertion.
    struct PodGuard(Option<Child>);

    impl PodGuard {
        fn new(child: Child) -> Self {
            Self(Some(child))
        }

        fn kill_and_wait(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        fn wait_exit(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.wait();
            }
        }

        fn id(&self) -> u32 {
            self.0.as_ref().expect("child is running").id()
        }
    }

    impl Drop for PodGuard {
        fn drop(&mut self) {
            self.kill_and_wait();
        }
    }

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
        lease: &str,
        marker: Option<&std::path::Path>,
        skew_clock: bool,
    ) -> PodGuard {
        let exe = std::env::current_exe().expect("the test binary");
        let mut command = if skew_clock {
            let mut command = Command::new("faketime");
            command.arg("-f").arg("+1h").arg(exe);
            command
        } else {
            Command::new(exe)
        };
        command
            .arg("--exact")
            .arg(test_name())
            .arg("--nocapture")
            .env(POD_MODE, mode)
            .env("FERROFIN_HA_LEASE", lease)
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
        if let Some(marker) = marker {
            command.env("FERROFIN_HA_MARKER", marker);
        }
        command.stdout(Stdio::null()).stderr(Stdio::null());
        PodGuard::new(command.spawn().expect("spawn a pod process"))
    }

    async fn connect_pod_db() -> Database {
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
        Database::connect_postgres(&settings, Some(2), Some(128))
            .await
            .expect("pod database")
    }

    /// What a pod process does.
    async fn run_pod(mode: &str) {
        let db = connect_pod_db().await;
        let lease_name = std::env::var("FERROFIN_HA_LEASE").unwrap_or_else(|_| "ha:14".to_owned());
        match mode {
            // Pod A takes the lease, then parks until the parent SIGKILLs it.
            "hold" => {
                let _lease = HeldLease::acquire(&db, &lease_name, "pod-a")
                    .await
                    .expect("acquire")
                    .expect("the pod takes the lease");
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            // Pod A takes the lease, waits until the parent writes `go` while
            // it is SIGSTOPped, then attempts its stale fenced write and
            // reports the rows it changed to `result`.
            "probe" => {
                let lease = HeldLease::acquire(&db, &lease_name, "pod-a")
                    .await
                    .expect("acquire")
                    .expect("the pod takes the lease");
                let token = lease.token();
                let marker =
                    PathBuf::from(std::env::var("FERROFIN_HA_MARKER").expect("marker dir"));
                std::fs::write(marker.join("ready"), token.to_string()).expect("ready marker");
                while !marker.join("go").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let mut connection = db.writer().acquire().await.expect("writer");
                let changed = cluster_scan_requests::set_result_if_lease_owned(
                    &mut connection,
                    "ha14-probe",
                    &lease_name,
                    "pod-a",
                    token,
                    "stale",
                )
                .await
                .expect("probe write");
                std::fs::write(marker.join("result"), changed.to_string()).expect("result marker");
            }
            other => panic!("unknown pod mode {other}"),
        }
    }

    /// Expires `name`'s lease on the database clock, as a TTL would.
    async fn expire(db: &Database, name: &str) {
        let mut connection = db.writer().acquire().await.expect("acquire");
        cluster_leases::expire(&mut connection, name)
            .await
            .expect("expire");
    }

    async fn wait_for_owner(db: &Database, name: &str, owner: &str) -> i64 {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let mut connection = db.writer().acquire().await.expect("acquire");
                let lease = cluster_leases::read(&mut connection, name)
                    .await
                    .expect("read");
                drop(connection);
                if let Some(lease) = lease
                    && lease.owner_instance_id.as_deref() == Some(owner)
                {
                    return lease.fencing_token;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pod acquired the lease")
    }

    /// The heartbeat deadline shared by scans and captures expires only after
    /// a full TTL without a success.
    #[tokio::test(start_paused = true)]
    async fn heartbeat_deadline_expires_after_ttl_without_success() {
        let mut deadline = HeartbeatDeadline::new(100);
        assert!(!deadline.expired());
        tokio::time::advance(Duration::from_millis(99)).await;
        assert!(!deadline.expired());
        tokio::time::advance(Duration::from_millis(2)).await;
        assert!(deadline.expired());
        deadline.mark_ok();
        assert!(!deadline.expired());
        tokio::time::advance(Duration::from_millis(50)).await;
        deadline.mark_ok();
        tokio::time::advance(Duration::from_millis(50)).await;
        assert!(!deadline.expired(), "successful heartbeats keep it alive");
    }

    /// A renewal that cannot reach the database fails closed once its TTL
    /// passes without a heartbeat: the work stops.
    #[tokio::test]
    async fn lease_renewal_fails_closed_after_ttl_without_a_connection() {
        let db = test_db().await;
        let mut lease = HeldLease::acquire_with_ttl(&db, "ha:fail-closed", "pod-a", 100)
            .await
            .expect("acquire")
            .expect("lease");
        lease.start_renewal();
        db.close().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !lease.lost() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a renewal that fails past the TTL marks the lease lost");
    }

    /// `HA-14`: a pod killed right after acquiring holds no durable claim; once
    /// its lease expires another pod takes over with a higher fence, the
    /// zombie's renew/release match nothing, and a SIGSTOPped zombie resumed
    /// after takeover makes its fenced write update zero rows.
    #[allow(clippy::too_many_lines)] // SIGKILL, takeover, SIGSTOP/SIGCONT probe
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
        let mut pod = spawn_pod(&test.settings, "hold", "ha:14", None, false);
        let first = wait_for_owner(&db, "ha:14", "pod-a").await;

        // SIGKILL: no shutdown path, no release.
        pod.kill_and_wait();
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
        cluster_scan_requests::enqueue(
            &mut connection,
            &ScanRequestRecord {
                request_key: "ha14-probe".to_owned(),
                target_kind: "all".to_owned(),
                priority: 1,
                ..ScanRequestRecord::default()
            },
        )
        .await
        .expect("probe row");
        drop(connection);

        // SIGSTOP variant: the old owner is paused holding the row, expires,
        // another pod takes over, then the old owner is resumed and its
        // fenced write (guarded by its stale token) changes zero rows.
        let marker = tempfile::tempdir().expect("marker dir");
        let mut zombie = spawn_pod(
            &test.settings,
            "probe",
            "ha:14-zombie",
            Some(marker.path()),
            false,
        );
        let _ = wait_for_owner(&db, "ha:14-zombie", "pod-a").await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while !marker.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("probe pod ready");
        let stopped = Command::new("kill")
            .arg("-STOP")
            .arg(zombie.id().to_string())
            .status()
            .expect("SIGSTOP");
        assert!(stopped.success(), "SIGSTOP sent");
        expire(&db, "ha:14-zombie").await;
        let survivor = HeldLease::acquire(&db, "ha:14-zombie", "pod-b")
            .await
            .expect("acquire")
            .expect("takeover while the zombie is stopped");
        std::fs::write(marker.path().join("go"), "go").expect("go marker");
        let resumed = Command::new("kill")
            .arg("-CONT")
            .arg(zombie.id().to_string())
            .status()
            .expect("SIGCONT");
        assert!(resumed.success(), "SIGCONT sent");
        tokio::time::timeout(Duration::from_secs(30), async {
            while !marker.path().join("result").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("zombie probe result");
        zombie.wait_exit();
        let changed = std::fs::read_to_string(marker.path().join("result")).expect("result");
        assert_eq!(
            changed.trim(),
            "0",
            "the zombie's fenced write changed no rows"
        );
        let mut connection = db.writer().acquire().await.expect("acquire");
        let probe = cluster_scan_requests::active(&mut connection, "ha14-probe")
            .await
            .expect("active row")
            .expect("probe row");
        assert!(
            cluster_scan_requests::by_id(&mut connection, probe.id)
                .await
                .expect("by id")
                .expect("row")
                .result
                .is_none(),
            "the stale fenced write left the protected row untouched"
        );
        assert!(survivor.still_owned(&mut connection).await.expect("check"));
    }

    /// `HA-15`: lease expiry uses the database clock across two processes: a
    /// live row held by another process is not acquirable; a past expiry on
    /// the database clock is, and the fence only grows.
    #[tokio::test]
    async fn ha_15_lease_expiry_uses_the_database_clock() {
        if let Ok(mode) = std::env::var(POD_MODE) {
            run_pod(&mode).await;
            return;
        }
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db_a = test.open().await;
        let db_b = test.open().await;
        // Two processes; the optional libfaketime wrapper is used when the
        // host has `faketime` (its clock skew does not move the DB clock).
        let faketime = Command::new("faketime")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
        let mut pod = spawn_pod(&test.settings, "hold", "ha:15", None, faketime);
        let first = wait_for_owner(&db_a, "ha:15", "pod-a").await;
        assert!(
            HeldLease::acquire(&db_b, "ha:15", "pod-b")
                .await
                .expect("acquire")
                .is_none(),
            "a live lease is not acquirable, even when the holder's clock is skewed"
        );

        // A past expiry on the database clock frees it.
        expire(&db_a, "ha:15").await;
        let second = HeldLease::acquire(&db_b, "ha:15", "pod-b")
            .await
            .expect("acquire")
            .expect("the expired lease is acquirable");
        assert!(second.token() > first, "the fence only grows");
        pod.kill_and_wait();

        let mut connection = db_a.writer().acquire().await.expect("acquire");
        assert!(
            !cluster_leases::still_owned(&mut connection, "ha:15", "pod-a", first)
                .await
                .expect("check"),
            "the old holder is fenced out"
        );
        assert!(second.still_owned(&mut connection).await.expect("check"));
    }

    /// The PostgreSQL fence check takes the lease row lock: a takeover waits
    /// for the fenced transaction to commit before it bumps the fence.
    #[tokio::test]
    async fn still_owned_locks_the_lease_row_until_commit() {
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db_a = test.open().await;
        let db_b = test.open().await;
        let held = HeldLease::acquire(&db_a, "ha:locked", "pod-a")
            .await
            .expect("acquire")
            .expect("lease");
        let mut transaction = db_a.begin_row_write().await.expect("begin");
        assert!(held.still_owned(&mut transaction).await.expect("fence"));
        // Expire the row inside the locking transaction: a takeover now has to
        // wait for the lock to be released at commit.
        cluster_leases::expire(&mut transaction, "ha:locked")
            .await
            .expect("expire in lock transaction");

        let db_b_task = db_b.clone();
        let mut takeover =
            tokio::spawn(async move { HeldLease::acquire(&db_b_task, "ha:locked", "pod-b").await });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut takeover)
                .await
                .is_err(),
            "a takeover blocks on the fence row lock"
        );
        transaction.commit().await.expect("commit");
        let acquired = takeover
            .await
            .expect("join")
            .expect("acquire")
            .expect("after commit the takeover succeeds");
        assert_eq!(acquired.token(), held.token() + 1);
    }

    /// The database-wide writer advisory lock simulates a long scan or
    /// migration. While another connection holds it past a TTL, the
    /// coordination-pool lease heartbeat keeps renewing and the transcode
    /// fenced publish keeps ownership; the old `writer().begin_write()` path
    /// blocks past the TTL and then renews too late (fence lost).
    mod postgres {
        use super::*;

        #[tokio::test]
        #[allow(clippy::too_many_lines)]
        async fn postgres_heartbeats_survive_the_database_wide_writer_lock_past_ttl() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let test = server.migrated().await;
            let db_holder = test.open().await;
            let db_new = test.open().await;
            let db_old = test.open().await;
            // Wide margins over scheduling stalls: every heartbeat interval is
            // a fifth of the TTL, and the expiry check below polls the database
            // clock instead of sleeping a fixed remainder.
            let ttl_ms = 2_000;
            let step = Duration::from_millis(400);

            let mut lease = HeldLease::acquire_with_ttl(&db_new, "ha:long-writer", "pod-b", ttl_ms)
                .await
                .expect("acquire")
                .expect("lease");
            let lease_token = lease.token();
            lease.start_renewal();

            let job = TranscodeJob {
                output_id: "long-writer-out".to_owned(),
                staging_dir: "/staging".to_owned(),
                playlist_path: "/hls/long-writer-out.m3u8".to_owned(),
                ..TranscodeJob::default()
            };
            let mut transaction = db_new
                .begin_coordination_write()
                .await
                .expect("coordination tx");
            let fence = cluster_transcodes::acquire(&mut transaction, &job, "pod-b", ttl_ms)
                .await
                .expect("acquire transcode")
                .expect("fresh transcode row")
                .fence;
            transaction.commit().await.expect("commit acquire");

            // Hold the database-wide writer lock, as a long scan batch or
            // migration would.
            let holder = db_holder
                .writer()
                .begin_write()
                .await
                .expect("hold database-wide writer lock");

            // The old global-lock path: begin a writer transaction and renew
            // both records through it. It must not finish while the lock is
            // held.
            let old_db = db_old.clone();
            let mut old_path = tokio::spawn(async move {
                let mut transaction = old_db
                    .writer()
                    .begin_write()
                    .await
                    .expect("old global-lock transaction");
                let lease_ok = cluster_leases::renew(
                    &mut transaction,
                    "ha:long-writer",
                    "pod-b",
                    lease_token,
                    ttl_ms,
                )
                .await
                .expect("old lease renew");
                let transcode_ok = cluster_transcodes::renew(
                    &mut transaction,
                    "long-writer-out",
                    "pod-b",
                    fence,
                    ttl_ms,
                )
                .await
                .expect("old transcode renew");
                transaction.commit().await.expect("commit old path");
                (lease_ok, transcode_ok)
            });
            assert!(
                tokio::time::timeout(Duration::from_millis(500), &mut old_path)
                    .await
                    .is_err(),
                "the old global-lock path blocks on the database-wide advisory lock"
            );

            // The new path heartbeats the transcode row every 400 ms for
            // 2.4 s (> one full TTL) while the global lock is still held; the
            // lease renewal task runs every TTL/3 alongside it.
            let new_db = db_new.clone();
            let beats = tokio::spawn(async move {
                for segment in 0..6_i64 {
                    tokio::time::sleep(step).await;
                    let mut transaction = new_db
                        .begin_coordination_write()
                        .await
                        .expect("coordination tx");
                    let outcome = cluster_transcodes::publish_segment(
                        &mut transaction,
                        "long-writer-out",
                        "pod-b",
                        fence,
                        segment,
                        ttl_ms,
                    )
                    .await
                    .expect("fenced publish");
                    assert_eq!(outcome, PublishOutcome::Published);
                    transaction.commit().await.expect("commit publish");
                }
            });
            tokio::time::timeout(Duration::from_secs(20), beats)
                .await
                .expect("heartbeat loop finished")
                .expect("heartbeat task");

            assert!(
                !lease.lost(),
                "the lease heartbeat survived the global writer lock past its TTL"
            );
            let mut reader = db_new.pool().acquire().await.expect("reader");
            let lease_row = cluster_leases::read(&mut reader, "ha:long-writer")
                .await
                .expect("read lease")
                .expect("lease row");
            let now = cluster_transcodes::db_now_ms(&mut reader)
                .await
                .expect("database clock");
            assert_eq!(lease_row.owner_instance_id.as_deref(), Some("pod-b"));
            assert_eq!(lease_row.fencing_token, lease_token);
            assert!(
                lease_row.expires_at_ms > now,
                "lease expiry moved forward on the database clock while the writer lock was held"
            );
            let row = cluster_transcodes::by_id(&mut reader, "long-writer-out")
                .await
                .expect("read transcode row")
                .expect("transcode row");
            assert_eq!(row.owner_instance_id.as_deref(), Some("pod-b"));
            assert_eq!(row.fencing_token, fence);
            assert_eq!(
                row.completed_segment, 5,
                "fenced publishes advanced the cursor"
            );
            assert!(
                row.lease_expires_at_ms > now,
                "transcode lease stayed live past its TTL while the writer lock was held"
            );
            drop(reader);

            // The old path is still blocked.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut old_path)
                    .await
                    .is_err(),
                "the old path stayed blocked while the lock was held"
            );

            // Stop renewing the transcode row and wait on the database clock
            // until its lease has expired while the global lock is still held;
            // releasing the lock then lets the old path renew too late.
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let mut reader = db_new.pool().acquire().await.expect("reader");
                    let row = cluster_transcodes::by_id(&mut reader, "long-writer-out")
                        .await
                        .expect("read transcode row")
                        .expect("transcode row");
                    let now = cluster_transcodes::db_now_ms(&mut reader)
                        .await
                        .expect("database clock");
                    if row.lease_expires_at_ms <= now {
                        break;
                    }
                    drop(reader);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .expect("transcode lease expires on the database clock");
            holder.rollback().await.expect("release holder");
            let (_, old_transcode_ok) = tokio::time::timeout(Duration::from_secs(10), old_path)
                .await
                .expect("old path completes once the global lock is free")
                .expect("old path task");
            assert!(
                !old_transcode_ok,
                "the old global-lock path renewed after expiry and lost its fence"
            );
            lease.release().await;
        }
    }
}
