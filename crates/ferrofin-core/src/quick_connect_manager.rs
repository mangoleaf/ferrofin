//! [`FerrofinQuickConnect`] — the concrete [`QuickConnect`] pairing flow.
//!
//! Port of `Emby.Server.Implementations.QuickConnect.QuickConnectManager`. Quick
//! Connect is an in-memory pairing dance: a device initiates a request and gets
//! a short numeric **code** plus a long **secret**; a signed-in user authorizes
//! the code; the device then exchanges its secret for an authenticated session.
//! This unit-8 impl keeps the two C# `ConcurrentDictionary`s (pending requests
//! keyed by code, authorized sessions keyed by secret) behind a [`Mutex`], gates
//! everything on the injected
//! [`ServerConfigurationManager`]'s
//! `quick_connect_available` flag, and delegates the actual session creation to
//! the injected [`SessionManager`]'s
//! `authenticate_direct` (as the C# manager delegates to `AuthenticateDirect`).
//!
//! The trait's [`QuickConnect::get_authorized_request`] returns the
//! [`AuthenticationResultData`] minted at authorization (the C#
//! `AuthenticationResult`; the API layer rebuilds its `User` at the exchange
//! and adds `ServerId`).
//!
//! Expiry uses the same `REQUEST_TIMEOUT_MINUTES` window as C# (`Timeout = 10`);
//! stale requests and secrets are swept lazily on each state-changing call.
//!
//! Two accepted divergences harden the anonymous `POST /QuickConnect/Initiate`.
//! First, a drawn code that a pending request already holds is drawn again,
//! where C# `_currentRequests[code] = result` overwrites the other device's
//! request. Second, each remote IP and the server as a whole keep at most a
//! configured number of unauthorized requests
//! (`FERROFIN_QUICK_CONNECT_PENDING_PER_IP`,
//! `FERROFIN_QUICK_CONNECT_PENDING_TOTAL`), and the next Initiate drops that
//! IP's, or the server's, oldest one. C# has no cap.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use ferrofin_common::cryptography::constant_time_eq;
use ferrofin_db::{Database, cluster_quick_connect};
use ferrofin_model::quick_connect::QuickConnectResult;
use ferrofin_util::address_key::address_key;
use uuid::Uuid;

use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::AuthorizationInfo;
use ferrofin_traits::security::QuickConnect;
use ferrofin_traits::session::{AuthenticationRequest, AuthenticationResultData, SessionManager};

use crate::ha_leases::{HeldLease, OPERATION_TTL_MS};

use std::sync::Arc;

/// Minutes a pending request stays live before it expires (C# `Timeout = 10`).
const REQUEST_TIMEOUT_MINUTES: i64 = 10;

/// Number of decimal digits in a user-facing code (C# `CodeLength = 6`).
const CODE_LENGTH: u32 = 6;

/// Byte length of the opaque request secret (C# `GenerateSecureRandom(32)`).
const SECRET_BYTES: usize = 32;

/// Unauthorized requests one remote IP may hold at once when the server config
/// sets no `quick_connect_pending_per_ip` (a Ferrofin setting; C# has no cap).
pub const DEFAULT_PENDING_PER_IP: usize = 10;

/// Unauthorized requests the server holds at once, from every IP together,
/// when the server config sets no `quick_connect_pending_total` (a Ferrofin
/// setting; C# has no cap).
pub const DEFAULT_PENDING_TOTAL: usize = 128;

/// A pending request plus the [`address_key`] of the remote IP that initiated
/// it, for the per-IP cap (`None`: no address, or one that does not parse). It
/// stays out of [`QuickConnectResult`], which is the wire DTO.
struct PendingRequest {
    result: QuickConnectResult,
    address: Option<IpAddr>,
}

/// How many distinct `CODE_LENGTH`-digit codes [`FerrofinQuickConnect::generate_code`] draws from.
const CODE_SPACE: usize = 10usize.pow(CODE_LENGTH) - 10usize.pow(CODE_LENGTH - 1);

/// A code from `draw` that no pending request holds, drawing again on a
/// collision. `None` once every code is taken.
fn draw_free_code(
    requests: &HashMap<String, PendingRequest>,
    mut draw: impl FnMut() -> String,
) -> Option<String> {
    if requests.len() >= CODE_SPACE {
        return None;
    }
    loop {
        let code = draw();
        if !requests.contains_key(&code) {
            return Some(code);
        }
    }
}

/// Drops the oldest unauthorized requests `counted` picks until fewer than
/// `limit` are left, so the request about to be added stays within it.
/// Authorized requests are kept: their device is still collecting its session.
// ponytail: O(n) scan per Initiate, bounded by the total cap, as the status poll is.
fn make_room(
    requests: &mut HashMap<String, PendingRequest>,
    limit: usize,
    counted: impl Fn(&PendingRequest) -> bool,
) {
    let counted = |p: &PendingRequest| !p.result.authenticated && counted(p);
    let held = requests.values().filter(|p| counted(p)).count();
    if held < limit {
        return;
    }
    let mut oldest: Vec<_> = requests
        .iter()
        .filter(|(_, p)| counted(p))
        .map(|(code, p)| (p.result.date_added, code.clone()))
        .collect();
    oldest.sort_unstable();
    for (_, code) in &oldest[..=held - limit] {
        requests.remove(code);
    }
}

/// An authorized secret's authentication result plus the time it was authorized
/// (for expiry), mirroring the C# `(DateTime, AuthenticationResult)` tuple.
struct AuthorizedSecret {
    authorized_at: chrono::DateTime<Utc>,
    result: AuthenticationResultData,
}

/// The concrete Quick Connect manager.
pub struct FerrofinQuickConnect {
    configuration_manager: Arc<dyn ServerConfigurationManager>,
    session_manager: Arc<dyn SessionManager>,
    /// Pending requests keyed by their user-facing code.
    current_requests: Mutex<HashMap<String, PendingRequest>>,
    /// Authorized sessions keyed by request secret.
    authorized_secrets: Mutex<HashMap<String, AuthorizedSecret>>,
    /// Unauthorized requests one remote IP may hold at once.
    pending_per_ip: usize,
    /// Unauthorized requests the server holds at once.
    pending_total: usize,
    /// When the server runs PostgreSQL, the shared request rows (HA-04);
    /// `None` keeps the maps as the only truth (SQLite, unit tests).
    cluster: Option<Database>,
    /// This process's instance id, the write lease's owner.
    origin: String,
}

impl std::fmt::Debug for FerrofinQuickConnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinQuickConnect")
            .finish_non_exhaustive()
    }
}

impl FerrofinQuickConnect {
    /// Creates a Quick Connect manager from its injected collaborators, with
    /// the [`DEFAULT_PENDING_PER_IP`] and [`DEFAULT_PENDING_TOTAL`] caps.
    #[must_use]
    pub fn new(
        configuration_manager: Arc<dyn ServerConfigurationManager>,
        session_manager: Arc<dyn SessionManager>,
    ) -> Self {
        Self::with_pending_limits(configuration_manager, session_manager, 0, 0)
    }

    /// Like [`Self::new`], with each remote IP holding at most
    /// `pending_per_ip` unauthorized requests (`0` = [`DEFAULT_PENDING_PER_IP`])
    /// and the server `pending_total` (`0` = [`DEFAULT_PENDING_TOTAL`]).
    #[must_use]
    pub fn with_pending_limits(
        configuration_manager: Arc<dyn ServerConfigurationManager>,
        session_manager: Arc<dyn SessionManager>,
        pending_per_ip: usize,
        pending_total: usize,
    ) -> Self {
        let or_default = |limit, default| if limit == 0 { default } else { limit };
        Self {
            configuration_manager,
            session_manager,
            current_requests: Mutex::new(HashMap::new()),
            authorized_secrets: Mutex::new(HashMap::new()),
            pending_per_ip: or_default(pending_per_ip, DEFAULT_PENDING_PER_IP),
            pending_total: or_default(pending_total, DEFAULT_PENDING_TOTAL),
            cluster: None,
            origin: crate::ha_leases::instance_id(),
        }
    }

    /// Shares the requests through `db`'s rows (PostgreSQL): initiate, poll,
    /// authorize and the one-time claim all run against
    /// `FerrofinQuickConnectRequests`, with expiry on the database clock.
    /// Without this the maps are the only truth, as on SQLite.
    #[must_use]
    pub fn with_cluster(mut self, db: Database) -> Self {
        self.cluster = Some(db);
        self
    }

    /// Errors unless Quick Connect is enabled in configuration (C#
    /// `AssertActive`).
    async fn assert_active(&self) -> Result<(), ServiceError> {
        if self.is_enabled_inner().await? {
            Ok(())
        } else {
            Err(ServiceError::unauthorized(
                "quick connect is not active on this server",
            ))
        }
    }

    /// Reads the live `quick_connect_available` toggle.
    async fn is_enabled_inner(&self) -> Result<bool, ServiceError> {
        Ok(self
            .configuration_manager
            .configuration()
            .await?
            .quick_connect_available)
    }

    /// A pseudo-random `CODE_LENGTH`-digit numeric code, derived from a v4 UUID's
    /// 122 random bits (the C# version scales 4 random bytes into the same range).
    fn generate_code() -> String {
        let n = u128::from_be_bytes(*Uuid::new_v4().as_bytes());
        let min = 10u128.pow(CODE_LENGTH - 1);
        let value = min + (n % CODE_SPACE as u128);
        value.to_string()
    }

    /// `SECRET_BYTES` CSPRNG bytes as uppercase hex (C# `GenerateSecureRandom`:
    /// `RandomNumberGenerator.Fill`, then `Convert.ToHexString`).
    fn generate_secret() -> String {
        use std::fmt::Write as _;
        let mut bytes = [0u8; SECRET_BYTES];
        rand::fill(&mut bytes[..]);
        let mut out = String::with_capacity(SECRET_BYTES * 2);
        for byte in bytes {
            let _ = write!(out, "{byte:02X}");
        }
        out
    }

    /// Removes pending requests and authorized secrets older than the timeout.
    fn expire_stale(&self) {
        let cutoff = Utc::now() - Duration::minutes(REQUEST_TIMEOUT_MINUTES);
        if let Ok(mut requests) = self.current_requests.lock() {
            requests.retain(|_, p| p.result.date_added >= cutoff);
        }
        if let Ok(mut secrets) = self.authorized_secrets.lock() {
            secrets.retain(|_, s| s.authorized_at >= cutoff);
        }
    }

    /// The shared-row backend, when the server runs PostgreSQL.
    fn cluster_db(&self) -> Option<&Database> {
        self.cluster.as_ref()
    }

    /// Takes the cross-pod `quickconnect` write lease, waiting briefly for a
    /// peer's operation to finish (the advisory lock's phase-3 stand-in is the
    /// fenced row lease, section 4.7 of the HA design).
    async fn acquire_write_lease(&self, db: &Database) -> Result<HeldLease, ServiceError> {
        let Some(mut lease) = HeldLease::acquire_waiting(
            db,
            "quickconnect",
            &self.origin,
            OPERATION_TTL_MS,
            std::time::Duration::from_secs(60),
        )
        .await?
        else {
            return Err(ServiceError::busy(
                "the quick connect write lease is held",
                1,
            ));
        };
        lease.start_renewal();
        Ok(lease)
    }

    /// The wire DTO of one row.
    fn result_from_record(record: &cluster_quick_connect::RequestRecord) -> QuickConnectResult {
        let created =
            DateTime::from_timestamp_millis(record.created_at_ms).unwrap_or_else(Utc::now);
        let expires =
            DateTime::from_timestamp_millis(record.expires_at_ms).unwrap_or_else(Utc::now);
        QuickConnectResult {
            authenticated: record.authenticated != 0,
            secret: record.secret.clone().into(),
            code: record.code.clone(),
            device_id: record.device_id.clone().unwrap_or_default(),
            device_name: record.device_name.clone().unwrap_or_default(),
            app_name: record.client.clone().unwrap_or_default(),
            app_version: record.application_version.clone().unwrap_or_default(),
            // As the in-memory path pushes DateAdded one minute out on
            // authorization, the row's DateAdded is its expiry once authorized.
            date_added: if record.authenticated != 0 {
                expires
            } else {
                created
            },
        }
    }

    /// [`QuickConnect::try_connect`] against the shared rows.
    async fn try_connect_rows(
        &self,
        db: &Database,
        remote_ip: Option<String>,
        device_id: String,
        device: String,
        client: String,
        version: String,
    ) -> Result<QuickConnectResult, ServiceError> {
        let mut lease = self.acquire_write_lease(db).await?;
        let outcome = self
            .try_connect_rows_locked(
                db, remote_ip, device_id, device, client, version, &mut lease,
            )
            .await;
        lease.release().await;
        outcome
    }

    /// [`try_connect_rows`](Self::try_connect_rows) with the `quickconnect`
    /// write lease held; the token is checked in the writing transaction (I3).
    #[allow(clippy::too_many_arguments)]
    async fn try_connect_rows_locked(
        &self,
        db: &Database,
        remote_ip: Option<String>,
        device_id: String,
        device: String,
        client: String,
        version: String,
        lease: &mut HeldLease,
    ) -> Result<QuickConnectResult, ServiceError> {
        let mut transaction = db
            .begin_row_write()
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        cluster_quick_connect::expire(&mut transaction)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        let per_ip = i64::try_from(self.pending_per_ip).unwrap_or(i64::MAX);
        let held = cluster_quick_connect::pending_for_ip(&mut transaction, remote_ip.as_deref())
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        if held >= per_ip {
            cluster_quick_connect::drop_oldest_for_ip(
                &mut transaction,
                remote_ip.as_deref(),
                held - per_ip + 1,
            )
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        }
        let total = i64::try_from(self.pending_total).unwrap_or(i64::MAX);
        let held_total = cluster_quick_connect::pending_total(&mut transaction)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        if held_total >= total {
            cluster_quick_connect::drop_oldest(&mut transaction, held_total - total + 1)
                .await
                .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        }
        let taken: std::collections::HashSet<String> =
            cluster_quick_connect::codes(&mut transaction)
                .await
                .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?
                .into_iter()
                .collect();
        if taken.len() >= CODE_SPACE {
            return Err(ServiceError::backend("every quick connect code is in use"));
        }
        let code = loop {
            let drawn = Self::generate_code();
            if !taken.contains(&drawn) {
                break drawn;
            }
        };
        let secret = Self::generate_secret();
        let record = cluster_quick_connect::RequestRecord {
            code: code.clone(),
            secret: secret.clone(),
            device_id: Some(device_id.clone()),
            device_name: Some(device.clone()),
            client: Some(client.clone()),
            application_version: Some(version.clone()),
            remote_ip,
            ..cluster_quick_connect::RequestRecord::default()
        };
        let created_at_ms = cluster_quick_connect::insert(
            &mut transaction,
            &record,
            REQUEST_TIMEOUT_MINUTES * 60 * 1000,
        )
        .await
        .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        if !lease
            .still_owned(&mut transaction)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?
        {
            let _ = transaction.rollback().await;
            return Err(ServiceError::busy(
                "the quick connect write lease was lost",
                1,
            ));
        }
        transaction
            .commit()
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        Ok(QuickConnectResult {
            authenticated: false,
            secret: secret.into(),
            code,
            device_id,
            device_name: device,
            app_name: client,
            app_version: version,
            date_added: DateTime::from_timestamp_millis(created_at_ms).unwrap_or_else(Utc::now),
        })
    }

    /// [`QuickConnect::check_request_status`] against the shared rows.
    async fn check_request_status_rows(
        &self,
        db: &Database,
        secret: &str,
    ) -> Result<QuickConnectResult, ServiceError> {
        let mut transaction = db
            .begin_row_write()
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        cluster_quick_connect::expire(&mut transaction)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        let record = cluster_quick_connect::by_secret(&mut transaction, secret)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        transaction
            .commit()
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        let record = record
            .filter(|record| constant_time_eq(record.secret.as_bytes(), secret.as_bytes()))
            .ok_or_else(|| {
                ServiceError::not_found("unable to find request with provided secret")
            })?;
        Ok(Self::result_from_record(&record))
    }

    /// [`QuickConnect::authorize_request`] against the shared rows. The
    /// authorization is one guarded statement that records both the flag and
    /// the authorizing user, so a crash leaves a complete authorized request,
    /// never an authenticated shell without a user.
    async fn authorize_request_rows(
        &self,
        db: &Database,
        user_id: Uuid,
        code: &str,
    ) -> Result<bool, ServiceError> {
        let mut lease = self.acquire_write_lease(db).await?;
        let outcome = self
            .authorize_request_rows_locked(db, user_id, code, &mut lease)
            .await;
        lease.release().await;
        outcome
    }

    /// [`authorize_request_rows`](Self::authorize_request_rows) with the
    /// `quickconnect` write lease held; the token is checked in the writing
    /// transaction (I3).
    async fn authorize_request_rows_locked(
        &self,
        db: &Database,
        user_id: Uuid,
        code: &str,
        lease: &mut HeldLease,
    ) -> Result<bool, ServiceError> {
        let mut transaction = db
            .begin_row_write()
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        cluster_quick_connect::expire(&mut transaction)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        let record = cluster_quick_connect::by_code(&mut transaction, code)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        let Some(record) = record else {
            return Err(ServiceError::not_found("unable to find request"));
        };
        if record.authenticated != 0 {
            return Err(ServiceError::invalid_input("request is already authorized"));
        }
        let authorized =
            cluster_quick_connect::authorize(&mut transaction, code, &user_id.to_string())
                .await
                .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        if !lease
            .still_owned(&mut transaction)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?
        {
            let _ = transaction.rollback().await;
            return Err(ServiceError::busy(
                "the quick connect write lease was lost",
                1,
            ));
        }
        transaction
            .commit()
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        if authorized.is_none() {
            return Err(ServiceError::invalid_input("request is already authorized"));
        }
        Ok(true)
    }

    /// Releases a claim whose session mint failed, so the device can retry
    /// until the request expires.
    async fn release_claim_rows(&self, db: &Database, secret: &str, claimed_at_ms: i64) {
        let result = async {
            let mut transaction = db.begin_row_write().await?;
            let released =
                cluster_quick_connect::release_claim(&mut transaction, secret, claimed_at_ms)
                    .await?;
            transaction.commit().await?;
            Ok::<u64, ferrofin_db::DbError>(released)
        }
        .await;
        if let Err(err) = result {
            tracing::warn!(%err, "quick connect: failed to release a claim after mint failure");
        }
    }

    /// [`QuickConnect::get_authorized_request`] against the shared rows: the
    /// claim is the one-time use and the session and access token are minted
    /// only now, after the claim commits, so no token is ever stored in the
    /// database. A mint failure releases the claim for a retry.
    async fn get_authorized_request_rows(
        &self,
        db: &Database,
        secret: &str,
    ) -> Result<AuthenticationResultData, ServiceError> {
        let mut transaction = db
            .begin_row_write()
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        cluster_quick_connect::expire(&mut transaction)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        let record = cluster_quick_connect::claim(&mut transaction, secret)
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        transaction
            .commit()
            .await
            .map_err(|err| ServiceError::backend(format!("quick connect: {err}")))?;
        let Some(record) = record else {
            return Err(ServiceError::not_found("unable to find request"));
        };
        let Some(user_id) = record
            .user_id
            .as_deref()
            .and_then(|text| Uuid::parse_str(text).ok())
        else {
            if let Some(claimed_at_ms) = record.claimed_at_ms {
                self.release_claim_rows(db, secret, claimed_at_ms).await;
            }
            return Err(ServiceError::backend(
                "quick connect request has no authorizing user",
            ));
        };
        let request = AuthenticationRequest {
            user_id: Some(user_id),
            device_id: record.device_id.clone(),
            device_name: record.device_name.clone(),
            app: record.client.clone(),
            app_version: record.application_version.clone(),
            ..AuthenticationRequest::default()
        };
        match self.session_manager.authenticate_direct(&request).await {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(claimed_at_ms) = record.claimed_at_ms {
                    self.release_claim_rows(db, secret, claimed_at_ms).await;
                }
                Err(err)
            }
        }
    }
}

#[async_trait]
impl QuickConnect for FerrofinQuickConnect {
    async fn is_enabled(&self) -> Result<bool, ServiceError> {
        self.is_enabled_inner().await
    }

    async fn try_connect(
        &self,
        authorization_info: &AuthorizationInfo,
    ) -> Result<QuickConnectResult, ServiceError> {
        // C# asserts the four device/client fields are present.
        let device_id = authorization_info
            .device_id
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ServiceError::invalid_input("device id is required"))?;
        let device = authorization_info
            .device
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ServiceError::invalid_input("device name is required"))?;
        let client = authorization_info
            .client
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ServiceError::invalid_input("client name is required"))?;
        let version = authorization_info
            .version
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ServiceError::invalid_input("client version is required"))?;

        self.assert_active().await?;
        let address = authorization_info
            .remote_endpoint
            .as_deref()
            .and_then(|ip| ip.parse().ok())
            .map(address_key);
        let remote_ip = address.map(|key| key.to_string());
        if let Some(db) = self.cluster_db() {
            return self
                .try_connect_rows(db, remote_ip, device_id, device, client, version)
                .await;
        }
        self.expire_stale();
        let mut requests = self
            .current_requests
            .lock()
            .map_err(|_| ServiceError::backend("quick connect state poisoned"))?;
        // The IP's own first: past both caps it loses its oldest, not another IP's too.
        make_room(&mut requests, self.pending_per_ip, |p| p.address == address);
        make_room(&mut requests, self.pending_total, |_| true);
        let code = draw_free_code(&requests, Self::generate_code)
            .ok_or_else(|| ServiceError::backend("every quick connect code is in use"))?;

        let result = QuickConnectResult {
            authenticated: false,
            secret: Self::generate_secret().into(),
            code,
            device_id,
            device_name: device,
            app_name: client,
            app_version: version,
            date_added: Utc::now(),
        };
        requests.insert(
            result.code.clone(),
            PendingRequest {
                result: result.clone(),
                address,
            },
        );
        Ok(result)
    }

    async fn check_request_status(&self, secret: &str) -> Result<QuickConnectResult, ServiceError> {
        self.assert_active().await?;
        if let Some(db) = self.cluster_db() {
            return self.check_request_status_rows(db, secret).await;
        }
        self.expire_stale();

        let requests = self
            .current_requests
            .lock()
            .map_err(|_| ServiceError::backend("quick connect state poisoned"))?;
        // Constant-time, so the anonymous poll's timing says nothing about how much of a
        // guess matched (upstream's `Secret == secret` is a plain ordinal compare).
        // ponytail: O(n) secret scan under the lock, bounded by the total cap; add a
        // secret→code index if that is ever set high enough to show.
        requests
            .values()
            .find(|p| constant_time_eq(p.result.secret.expose().as_bytes(), secret.as_bytes()))
            .map(|p| p.result.clone())
            .ok_or_else(|| ServiceError::not_found("unable to find request with provided secret"))
    }

    async fn authorize_request(&self, user_id: Uuid, code: &str) -> Result<bool, ServiceError> {
        self.assert_active().await?;
        if let Some(db) = self.cluster_db() {
            return self.authorize_request_rows(db, user_id, code).await;
        }
        self.expire_stale();

        // Snapshot the pending request AND claim it in the same critical
        // section, then release the lock for the async call below. Checking
        // "already authorized" against a snapshot and only flipping the flag
        // after the await let two concurrent authorizations of one code both
        // pass the check and both mint a session — the guard is only a guard if
        // the winner is decided before anyone awaits.
        let request = {
            let mut requests = self
                .current_requests
                .lock()
                .map_err(|_| ServiceError::backend("quick connect state poisoned"))?;
            let pending = &mut requests
                .get_mut(code)
                .ok_or_else(|| ServiceError::not_found("unable to find request"))?
                .result;
            if pending.authenticated {
                return Err(ServiceError::invalid_input("request is already authorized"));
            }
            pending.authenticated = true;
            pending.clone()
        };

        // Open a session for the authorizing user with the request's device.
        // Its result, token included, is what the secret exchange hands back.
        let result = match self
            .session_manager
            .authenticate_direct(&AuthenticationRequest {
                user_id: Some(user_id),
                device_id: Some(request.device_id.clone()),
                device_name: Some(request.device_name.clone()),
                app: Some(request.app_name.clone()),
                app_version: Some(request.app_version.clone()),
                ..AuthenticationRequest::default()
            })
            .await
        {
            Ok(result) => result,
            Err(err) => {
                // The claim above must not outlive a failed authorization, or a
                // transient error would burn the code for good.
                if let Ok(mut requests) = self.current_requests.lock()
                    && let Some(pending) = requests.get_mut(code)
                {
                    pending.result.authenticated = false;
                }
                return Err(err);
            }
        };

        // Record the authorized secret, then push the request's expiry one
        // minute out so the client can still observe authorization (mirrors the
        // C# `DateAdded = UtcNow + 1min`); the flag itself was set above.
        self.authorized_secrets
            .lock()
            .map_err(|_| ServiceError::backend("quick connect state poisoned"))?
            .insert(
                request.secret.expose().to_owned(),
                AuthorizedSecret {
                    authorized_at: Utc::now(),
                    result,
                },
            );

        let mut requests = self
            .current_requests
            .lock()
            .map_err(|_| ServiceError::backend("quick connect state poisoned"))?;
        if let Some(pending) = requests.get_mut(code) {
            pending.result.authenticated = true;
            pending.result.date_added = Utc::now() + Duration::minutes(1);
        }
        Ok(true)
    }

    async fn get_authorized_request(
        &self,
        secret: &str,
    ) -> Result<AuthenticationResultData, ServiceError> {
        self.assert_active().await?;
        if let Some(db) = self.cluster_db() {
            return self.get_authorized_request_rows(db, secret).await;
        }
        self.expire_stale();

        let secrets = self
            .authorized_secrets
            .lock()
            .map_err(|_| ServiceError::backend("quick connect state poisoned"))?;
        secrets
            .get(secret)
            .map(|s| s.result.clone())
            .ok_or_else(|| ServiceError::not_found("unable to find request"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ferrofin_db::entities::security::DeviceEntity;
    use ferrofin_model::dto::SessionInfoDto;
    use ferrofin_model::session::{
        ClientCapabilities, GeneralCommand, MessageCommand, PlayRequest, PlaybackProgressInfo,
        PlaybackStartInfo, PlaybackStopInfo, PlaystateRequest, SessionMessageType, TranscodingInfo,
    };
    use uuid::Uuid;

    use ferrofin_traits::configuration::ServerConfigurationManager;
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::options::AuthorizationInfo;
    use ferrofin_traits::security::QuickConnect;
    use ferrofin_traits::session::{
        AuthenticationRequest, AuthenticationResultData, SessionManager,
    };

    use crate::configuration_manager::default_server_configuration;

    use std::collections::HashMap;

    use ferrofin_model::quick_connect::QuickConnectResult;

    use super::{
        DEFAULT_PENDING_PER_IP, FerrofinQuickConnect, PendingRequest, SECRET_BYTES, draw_free_code,
    };

    struct FixedConfig {
        enabled: bool,
    }
    #[async_trait]
    impl ServerConfigurationManager for FixedConfig {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("not used")
        }
        async fn configuration(
            &self,
        ) -> Result<std::sync::Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError>
        {
            let mut c = default_server_configuration();
            c.quick_connect_available = self.enabled;
            Ok(std::sync::Arc::new(c))
        }
        async fn update_configuration(
            &self,
            _config: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
            Ok(ferrofin_model::branding::BrandingOptions::default())
        }
        async fn update_branding(
            &self,
            _branding: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A session manager whose `authenticate_direct` returns a DTO tagged with
    /// the authenticated user's id; every other method is an unused stub.
    ///
    /// The two optional gates let a test pin one authorization *inside* the
    /// await — `entered` fires on entry, `release` is awaited before returning —
    /// so a second authorization can be raced against it deterministically.
    #[derive(Default)]
    struct FakeSessionManager {
        entered: Option<Arc<tokio::sync::Notify>>,
        release: Option<Arc<tokio::sync::Notify>>,
        fail: bool,
    }

    #[async_trait]
    impl SessionManager for FakeSessionManager {
        async fn authenticate_direct(
            &self,
            request: &AuthenticationRequest,
        ) -> Result<AuthenticationResultData, ServiceError> {
            if self.fail {
                return Err(ServiceError::backend("session mint failed"));
            }
            if let Some(entered) = &self.entered {
                entered.notify_one();
            }
            if let Some(release) = &self.release {
                release.notified().await;
            }
            Ok(AuthenticationResultData {
                user: ferrofin_model::dto::UserDto::default(),
                session: SessionInfoDto {
                    user_id: request.user_id.unwrap_or_default(),
                    device_id: request.device_id.clone(),
                    ..SessionInfoDto::default()
                },
                access_token: "quick-connect-token".into(),
            })
        }
        async fn authenticate_new_session(
            &self,
            _request: &AuthenticationRequest,
        ) -> Result<AuthenticationResultData, ServiceError> {
            unimplemented!()
        }
        async fn log_session_activity(
            &self,
            _app_name: &str,
            _app_version: &str,
            _device_id: &str,
            _device_name: &str,
            _remote_endpoint: &str,
            _user: Option<&ferrofin_db::entities::users::UserEntity>,
        ) -> Result<SessionInfoDto, ServiceError> {
            unimplemented!()
        }
        async fn on_playback_start(&self, _info: &PlaybackStartInfo) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn on_playback_progress(
            &self,
            _info: &PlaybackProgressInfo,
            _is_automated: bool,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn on_playback_stopped(&self, _info: &PlaybackStopInfo) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn report_session_ended(&self, _session_id: &str) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn send_general_command(
            &self,
            _controlling_session_id: &str,
            _session_id: &str,
            _command: &GeneralCommand,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn send_message_command(
            &self,
            _controlling_session_id: &str,
            _session_id: &str,
            _command: &MessageCommand,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn send_play_command(
            &self,
            _controlling_session_id: &str,
            _session_id: &str,
            _command: &PlayRequest,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn send_playstate_command(
            &self,
            _controlling_session_id: &str,
            _session_id: &str,
            _command: &PlaystateRequest,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn send_message_to_admin_sessions(
            &self,
            _message_type: SessionMessageType,
            _data: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn send_message_to_user_sessions(
            &self,
            _user_ids: &[Uuid],
            _message_type: SessionMessageType,
            _data: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn send_restart_required_notification(&self) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn add_additional_user(
            &self,
            _session_id: &str,
            _user_id: Uuid,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn remove_additional_user(
            &self,
            _session_id: &str,
            _user_id: Uuid,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn report_now_viewing_item(
            &self,
            _session_id: &str,
            _item_id: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn report_capabilities(
            &self,
            _session_id: &str,
            _capabilities: &ClientCapabilities,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn report_transcoding_info(
            &self,
            _device_id: &str,
            _info: &TranscodingInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn clear_transcoding_info(&self, _device_id: &str) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn get_sessions(
            &self,
            _user_id: Uuid,
            _device_id: Option<&str>,
            _active_within_seconds: Option<i32>,
            _controllable_user_to_check: Option<Uuid>,
            _is_api_key: bool,
        ) -> Result<Vec<SessionInfoDto>, ServiceError> {
            unimplemented!()
        }
        async fn get_session_by_authentication_token(
            &self,
            _token: &str,
            _device_id: &str,
            _remote_endpoint: &str,
        ) -> Result<SessionInfoDto, ServiceError> {
            unimplemented!()
        }
        async fn logout(&self, _access_token: &str) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn logout_device(&self, _device: &DeviceEntity) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn revoke_user_tokens(
            &self,
            _user_id: Uuid,
            _current_access_token: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn close_live_stream_if_needed(
            &self,
            _live_stream_id: &str,
            _session_id: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
    }

    fn manager(enabled: bool) -> FerrofinQuickConnect {
        FerrofinQuickConnect::new(
            Arc::new(FixedConfig { enabled }),
            Arc::new(FakeSessionManager::default()),
        )
    }

    fn auth_info() -> AuthorizationInfo {
        AuthorizationInfo {
            device_id: Some("dev-1".to_owned()),
            device: Some("Phone".to_owned()),
            client: Some("Jellyfin Mobile".to_owned()),
            version: Some("1.0".to_owned()),
            ..AuthorizationInfo::default()
        }
    }

    #[tokio::test]
    async fn saved_toggle_gates_pending_and_authorized_requests_without_losing_them() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = Arc::new(
            crate::configuration_manager::FerrofinServerConfigurationManager::load(
                crate::app_paths::test_paths(tmp.path()),
            )
            .await
            .expect("load"),
        );
        let mgr =
            FerrofinQuickConnect::new(config.clone(), Arc::new(FakeSessionManager::default()));
        let pending = mgr.try_connect(&auth_info()).await.expect("initiate");
        let user = Uuid::new_v4();
        let mut settings = config.snapshot();
        settings.quick_connect_available = false;
        config
            .update_configuration(&settings)
            .await
            .expect("disable");
        assert!(!mgr.is_enabled().await.expect("enabled"));
        assert!(matches!(
            mgr.try_connect(&auth_info()).await,
            Err(ServiceError::Unauthorized(_))
        ));
        assert!(matches!(
            mgr.check_request_status(pending.secret.expose()).await,
            Err(ServiceError::Unauthorized(_))
        ));
        assert!(matches!(
            mgr.authorize_request(user, &pending.code).await,
            Err(ServiceError::Unauthorized(_))
        ));
        assert!(matches!(
            mgr.get_authorized_request(pending.secret.expose()).await,
            Err(ServiceError::Unauthorized(_))
        ));

        settings.quick_connect_available = true;
        config
            .update_configuration(&settings)
            .await
            .expect("enable");
        assert!(
            mgr.authorize_request(user, &pending.code)
                .await
                .expect("authorize retained request")
        );
        assert_eq!(
            mgr.get_authorized_request(pending.secret.expose())
                .await
                .expect("exchange")
                .session
                .user_id,
            user
        );
        settings.quick_connect_available = false;
        config
            .update_configuration(&settings)
            .await
            .expect("disable authorized request");
        assert!(matches!(
            mgr.get_authorized_request(pending.secret.expose()).await,
            Err(ServiceError::Unauthorized(_))
        ));
        settings.quick_connect_available = true;
        config
            .update_configuration(&settings)
            .await
            .expect("enable again");
        assert_eq!(
            mgr.get_authorized_request(pending.secret.expose())
                .await
                .expect("retained authorization")
                .session
                .user_id,
            user
        );
    }

    #[tokio::test]
    async fn full_pairing_flow() {
        let mgr = manager(true);
        let user_id = Uuid::new_v4();

        let request = mgr.try_connect(&auth_info()).await.expect("connect");
        assert!(!request.authenticated);
        assert_eq!(request.code.len(), 6);

        // Status by secret is visible and still unauthenticated.
        let status = mgr
            .check_request_status(request.secret.expose())
            .await
            .expect("status");
        assert!(!status.authenticated);

        // User authorizes the code.
        assert!(
            mgr.authorize_request(user_id, &request.code)
                .await
                .expect("authorize")
        );

        // The device exchanges its secret for the session and token minted at
        // authorization.
        let result = mgr
            .get_authorized_request(request.secret.expose())
            .await
            .expect("authorized");
        assert_eq!(result.access_token.expose(), "quick-connect-token");
        let session = result.session;
        assert_eq!(session.user_id, user_id);
        assert_eq!(session.device_id.as_deref(), Some("dev-1"));

        // Re-authorizing the same code now fails.
        let err = mgr
            .authorize_request(user_id, &request.code)
            .await
            .expect_err("double");
        assert!(matches!(err, ServiceError::InvalidInput(_)));
    }

    /// One code, two simultaneous authorizations: the "already authorized"
    /// guard must reject the second even though the first has not returned yet.
    ///
    /// The first authorization is held inside `authenticate_direct` while the
    /// second runs, which is exactly the window two `POST /QuickConnect/Authorize`
    /// requests occupy. Checking the flag on a snapshot and only setting it
    /// after the await let both through, minting two sessions for one code and
    /// leaving whichever landed last bound to the secret.
    #[tokio::test]
    async fn a_second_authorization_cannot_slip_past_the_first_mid_flight() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mgr = Arc::new(FerrofinQuickConnect::new(
            Arc::new(FixedConfig { enabled: true }),
            Arc::new(FakeSessionManager {
                entered: Some(Arc::clone(&entered)),
                release: Some(Arc::clone(&release)),
                fail: false,
            }),
        ));

        let request = mgr.try_connect(&auth_info()).await.expect("connect");

        let first = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            let code = request.code.clone();
            async move { mgr.authorize_request(Uuid::new_v4(), &code).await }
        });

        // The first authorization is now parked inside the session mint.
        entered.notified().await;

        // Bounded: an unclaimed code lets the second authorization walk into
        // the session mint too, where it parks behind the same gate — the
        // timeout turns that deadlock into a readable failure.
        let second = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mgr.authorize_request(Uuid::new_v4(), &request.code),
        )
        .await
        .expect("the loser must be refused without entering the session mint")
        .expect_err("the second authorization must lose");
        assert!(
            matches!(second, ServiceError::InvalidInput(_)),
            "the loser is refused as already authorized, not served: {second:?}"
        );

        release.notify_one();
        assert!(first.await.expect("join").expect("first authorization"));
    }

    #[tokio::test]
    async fn disabled_rejects_everything() {
        let mgr = manager(false);
        assert!(!mgr.is_enabled().await.expect("enabled"));
        let err = mgr.try_connect(&auth_info()).await.expect_err("disabled");
        assert!(matches!(err, ServiceError::Unauthorized(_)));
    }

    #[tokio::test]
    async fn missing_device_fields_are_rejected() {
        let mgr = manager(true);
        let err = mgr
            .try_connect(&AuthorizationInfo::default())
            .await
            .expect_err("no device");
        assert!(matches!(err, ServiceError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn unknown_secret_and_code_are_not_found() {
        let mgr = manager(true);
        assert!(matches!(
            mgr.check_request_status("nope").await.expect_err("secret"),
            ServiceError::NotFound(_)
        ));
        assert!(matches!(
            mgr.authorize_request(Uuid::new_v4(), "000000")
                .await
                .expect_err("code"),
            ServiceError::NotFound(_)
        ));
        assert!(matches!(
            mgr.get_authorized_request("nope").await.expect_err("auth"),
            ServiceError::NotFound(_)
        ));
    }

    /// The constant-time poll matches exactly what upstream's ordinal `==` does.
    #[tokio::test]
    async fn the_status_poll_finds_only_the_exact_secret() {
        let mgr = manager(true);
        let request = mgr.try_connect(&auth_info()).await.expect("connect");
        let secret = request.secret.expose();
        let last_flipped = format!(
            "{}{}",
            &secret[..secret.len() - 1],
            if secret.ends_with('0') { '1' } else { '0' }
        );
        for near_miss in [
            &secret[..secret.len() - 1],
            &format!("{secret}0"),
            &last_flipped,
            &secret.to_ascii_lowercase(),
            "",
        ] {
            if near_miss == secret {
                continue; // an all-digit secret has no lowercase twin
            }
            assert!(
                matches!(
                    mgr.check_request_status(near_miss).await,
                    Err(ServiceError::NotFound(_))
                ),
                "{near_miss:?} matched"
            );
        }
        assert_eq!(
            mgr.check_request_status(secret).await.expect("exact").code,
            request.code
        );
    }

    /// A secret is 64 uppercase hex characters (upstream's `Convert.ToHexString`),
    /// with none of a v4 UUID's fixed digits: the version at 12 and 44, the
    /// variant at 16 and 48.
    #[test]
    fn secrets_are_uppercase_hex_with_no_fixed_uuid_digits() {
        let secrets: Vec<String> = Vec::from_fn(256, |_| FerrofinQuickConnect::generate_secret());
        for secret in &secrets {
            assert_eq!(secret.len(), SECRET_BYTES * 2);
            assert!(
                secret
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F')),
                "not uppercase hex"
            );
        }
        let fixed = |i: usize, digits: &str| secrets.iter().all(|s| digits.contains(&s[i..=i]));
        for i in [12, 44] {
            assert!(!fixed(i, "4"), "char {i} is always the UUID version");
        }
        for i in [16, 48] {
            assert!(!fixed(i, "89AB"), "char {i} is always a UUID variant");
        }
    }

    fn auth_from(ip: &str) -> AuthorizationInfo {
        AuthorizationInfo {
            remote_endpoint: Some(ip.to_owned()),
            ..auth_info()
        }
    }

    async fn is_pending(mgr: &FerrofinQuickConnect, request: &QuickConnectResult) -> bool {
        mgr.check_request_status(request.secret.expose())
            .await
            .is_ok()
    }

    /// A drawn code that another pending request already holds is drawn again,
    /// never written over that request (upstream's `_currentRequests[code] =`
    /// overwrite would hand the other device's code to this one).
    #[test]
    fn a_taken_code_is_drawn_again() {
        let mut requests = HashMap::new();
        let taken = QuickConnectResult {
            code: "123456".to_owned(),
            ..QuickConnectResult::default()
        };
        requests.insert(
            taken.code.clone(),
            PendingRequest {
                result: taken,
                address: None,
            },
        );
        let mut draws = ["123456", "123456", "654321"].into_iter();
        let code = draw_free_code(&requests, || draws.next().expect("draw").to_owned());
        assert_eq!(code.as_deref(), Some("654321"));
        assert_eq!(draws.next(), None, "redrew until free, then stopped");
    }

    /// One remote IP holds at most the configured number of unauthorized
    /// requests; the next Initiate drops that IP's oldest, and no other IP's
    /// request or an authorized one is touched.
    #[tokio::test]
    async fn an_ip_over_its_pending_limit_loses_its_oldest_request() {
        let mgr = FerrofinQuickConnect::with_pending_limits(
            Arc::new(FixedConfig { enabled: true }),
            Arc::new(FakeSessionManager::default()),
            2,
            0,
        );
        let authorized = mgr.try_connect(&auth_from("10.0.0.1")).await.expect("a0");
        mgr.authorize_request(Uuid::new_v4(), &authorized.code)
            .await
            .expect("authorize");
        let other_ip = mgr.try_connect(&auth_from("10.0.0.2")).await.expect("b");
        let first = mgr.try_connect(&auth_from("10.0.0.1")).await.expect("a1");
        let second = mgr.try_connect(&auth_from("10.0.0.1")).await.expect("a2");
        let third = mgr.try_connect(&auth_from("10.0.0.1")).await.expect("a3");

        assert!(!is_pending(&mgr, &first).await, "oldest evicted");
        assert!(is_pending(&mgr, &second).await);
        assert!(is_pending(&mgr, &third).await);
        assert!(is_pending(&mgr, &other_ip).await, "other IP untouched");
        assert!(is_pending(&mgr, &authorized).await, "authorized untouched");
    }

    #[tokio::test]
    async fn the_default_pending_limit_applies_when_none_is_configured() {
        let mgr = FerrofinQuickConnect::with_pending_limits(
            Arc::new(FixedConfig { enabled: true }),
            Arc::new(FakeSessionManager::default()),
            0,
            0,
        );
        let mut sent = Vec::new();
        for _ in 0..=DEFAULT_PENDING_PER_IP {
            sent.push(
                mgr.try_connect(&auth_from("10.0.0.1"))
                    .await
                    .expect("connect"),
            );
        }
        assert!(!is_pending(&mgr, &sent[0]).await);
        assert!(is_pending(&mgr, &sent[1]).await);
    }

    /// The addresses of one IPv6 /64 share one budget, since a host usually
    /// holds the whole /64; another /64 keeps its own.
    #[tokio::test]
    async fn an_ipv6_client_is_counted_by_its_64() {
        let mgr = FerrofinQuickConnect::with_pending_limits(
            Arc::new(FixedConfig { enabled: true }),
            Arc::new(FakeSessionManager::default()),
            2,
            0,
        );
        let other = mgr.try_connect(&auth_from("2001:db8:1:3::1")).await;
        let other = other.expect("another /64");
        let mut sent = Vec::new();
        for host in 1..=3 {
            let auth = auth_from(&format!("2001:db8:1:2::{host}"));
            sent.push(mgr.try_connect(&auth).await.expect("connect"));
        }
        assert!(
            !is_pending(&mgr, &sent[0]).await,
            "the /64's oldest evicted"
        );
        assert!(is_pending(&mgr, &sent[1]).await);
        assert!(is_pending(&mgr, &sent[2]).await);
        assert!(is_pending(&mgr, &other).await, "another /64 untouched");
    }

    /// The server holds at most 128 unauthorized requests by default, however
    /// many addresses they come from. The next Initiate still succeeds and
    /// drops the oldest, never an authorized request.
    #[tokio::test]
    async fn the_server_over_its_pending_limit_loses_the_oldest_request() {
        let mgr = FerrofinQuickConnect::new(
            Arc::new(FixedConfig { enabled: true }),
            Arc::new(FakeSessionManager::default()),
        );
        let authorized = mgr.try_connect(&auth_from("10.0.1.0")).await.expect("a");
        mgr.authorize_request(Uuid::new_v4(), &authorized.code)
            .await
            .expect("authorize");
        let mut sent = Vec::new();
        for host in 0..=128 {
            let auth = auth_from(&format!("10.0.0.{host}"));
            sent.push(mgr.try_connect(&auth).await.expect("connect"));
        }
        assert!(!is_pending(&mgr, &sent[0]).await, "oldest evicted");
        for request in &sent[1..] {
            assert!(is_pending(&mgr, request).await, "{}", request.code);
        }
        assert!(is_pending(&mgr, &authorized).await, "authorized untouched");
    }

    /// An IP past its own limit while the server is at its limit loses its
    /// oldest request, and no other IP loses one. An IP allowed more than the
    /// server holds is stopped by the server's limit.
    #[rstest::rstest]
    #[case::the_ips_limit_first(2, 3, &[true, false, true, true])]
    #[case::the_servers_limit(5, 3, &[false, true, true, true])]
    #[tokio::test]
    async fn both_pending_limits_hold_together(
        #[case] per_ip: usize,
        #[case] total: usize,
        #[case] kept: &[bool],
    ) {
        let mgr = FerrofinQuickConnect::with_pending_limits(
            Arc::new(FixedConfig { enabled: true }),
            Arc::new(FakeSessionManager::default()),
            per_ip,
            total,
        );
        let mut sent = Vec::new();
        for ip in ["10.0.0.2", "10.0.0.1", "10.0.0.1", "10.0.0.1"] {
            sent.push(mgr.try_connect(&auth_from(ip)).await.expect("connect"));
        }
        let mut pending = Vec::new();
        for request in &sent {
            pending.push(is_pending(&mgr, request).await);
        }
        assert_eq!(pending, kept);
    }

    mod postgres {
        use std::sync::Arc;
        use std::time::Duration;

        use ferrofin_db::cluster_quick_connect;
        use ferrofin_db::test_support::postgres::TestServer;
        use ferrofin_db::{Database, sql};
        use ferrofin_traits::error::ServiceError;
        use ferrofin_traits::options::AuthorizationInfo;
        use ferrofin_traits::security::QuickConnect;
        use uuid::Uuid;

        use super::{FakeSessionManager, FixedConfig};
        use crate::FerrofinQuickConnect;

        fn cluster_manager(db: &Database) -> FerrofinQuickConnect {
            FerrofinQuickConnect::new(
                Arc::new(FixedConfig { enabled: true }),
                Arc::new(FakeSessionManager::default()),
            )
            .with_cluster(db.clone())
        }

        fn auth_from(ip: &str) -> AuthorizationInfo {
            AuthorizationInfo {
                device_id: Some("ha-device".to_owned()),
                device: Some("HA pod".to_owned()),
                client: Some("Web".to_owned()),
                version: Some("1.0".to_owned()),
                remote_endpoint: Some(ip.to_owned()),
                ..AuthorizationInfo::default()
            }
        }

        async fn row_by_code(db: &Database, code: &str) -> cluster_quick_connect::RequestRecord {
            let mut connection = db.pool().acquire().await.expect("acquire");
            cluster_quick_connect::by_code(&mut connection, code)
                .await
                .expect("by code")
                .expect("row")
        }

        /// `HA-04`: a request initiated on one pod is authorized on another,
        /// its secret exchanges once, an expired one cannot, and the minted
        /// session is the authorizing user's.
        #[allow(clippy::too_many_lines)] // one linear scenario: initiate, authorize, claim twice, expire
        #[tokio::test]
        async fn ha_04_quick_connect_crosses_pods() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let test = server.migrated().await;
            let db_a = test.open().await;
            let db_b = test.open().await;
            let pod_a = cluster_manager(&db_a);
            let pod_b = cluster_manager(&db_b);
            let user = Uuid::new_v4();

            // Pod A initiates; pod B sees and authorizes the code.
            let initiated = pod_a
                .try_connect(&auth_from("10.9.9.9"))
                .await
                .expect("initiate on A");
            let status = pod_b
                .check_request_status(initiated.secret.expose())
                .await
                .expect("status on B");
            assert!(!status.authenticated);
            assert!(
                pod_b
                    .authorize_request(user, &initiated.code)
                    .await
                    .expect("authorize on B")
            );

            // The authorizing user is recorded, and no token is stored.
            let stored = row_by_code(&db_a, &initiated.code).await;
            let user_text = user.to_string();
            assert_eq!(stored.user_id.as_deref(), Some(user_text.as_str()));
            assert_eq!(stored.claimed_at_ms, None);

            // The first exchange on A mints and returns the authorizing user's
            // session; a second on B gets nothing.
            let first = pod_a
                .get_authorized_request(initiated.secret.expose())
                .await
                .expect("first claim on A");
            assert_eq!(first.session.user_id, user);
            assert_eq!(first.access_token.expose(), "quick-connect-token");
            let second = pod_b
                .get_authorized_request(initiated.secret.expose())
                .await
                .expect_err("the secret is one-time");
            assert!(matches!(second, ServiceError::NotFound(_)), "{second:?}");
            let claimed = row_by_code(&db_a, &initiated.code).await;
            assert!(claimed.claimed_at_ms.is_some());

            // An authorized request past its expiry cannot be claimed, even
            // though the secret was never used.
            let fresh = pod_a
                .try_connect(&auth_from("10.9.9.10"))
                .await
                .expect("initiate again on A");
            pod_b
                .authorize_request(user, &fresh.code)
                .await
                .expect("authorize again on B");
            let mut transaction = db_b.begin_row_write().await.expect("begin");
            sql::query(
                r#"UPDATE "FerrofinQuickConnectRequests" SET "ExpiresAtMs" = 0
                    WHERE "Code" = ?1"#,
            )
            .bind(fresh.code.as_str())
            .execute(&mut *transaction)
            .await
            .expect("expire");
            transaction.commit().await.expect("commit");
            assert!(
                pod_a
                    .get_authorized_request(fresh.secret.expose())
                    .await
                    .is_err(),
                "an expired authorized request cannot be claimed"
            );
            assert!(
                cluster_quick_connect::by_code(
                    &mut db_a.pool().acquire().await.expect("acquire"),
                    &fresh.code
                )
                .await
                .expect("by code")
                .is_none(),
                "the expired request was swept"
            );

            // Pending expire by the database clock too: a short request is
            // swept by another pod's status poll.
            let pending = pod_a
                .try_connect(&auth_from("10.9.9.11"))
                .await
                .expect("pending");
            let mut transaction = db_a.begin_row_write().await.expect("begin");
            sql::query(
                r#"UPDATE "FerrofinQuickConnectRequests" SET "ExpiresAtMs" = 0
                    WHERE "Code" = ?1"#,
            )
            .bind(pending.code.as_str())
            .execute(&mut *transaction)
            .await
            .expect("expire pending");
            transaction.commit().await.expect("commit");
            assert!(
                pod_b
                    .check_request_status(pending.secret.expose())
                    .await
                    .is_err()
            );

            // The per-IP cap is shared across pods, keyed by the normalized
            // client address.
            let limited = FerrofinQuickConnect::with_pending_limits(
                Arc::new(FixedConfig { enabled: true }),
                Arc::new(FakeSessionManager::default()),
                2,
                0,
            )
            .with_cluster(db_a.clone());
            let other = cluster_manager(&db_b);
            let mut sent = Vec::new();
            for host in 1..=3 {
                let auth = auth_from(&format!("2001:db8:1:2::{host}"));
                let pod = if host % 2 == 0 { &other } else { &limited };
                sent.push(pod.try_connect(&auth).await.expect("connect"));
            }
            let mut pending = Vec::new();
            for request in &sent {
                pending.push(
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        limited.check_request_status(request.secret.expose()),
                    )
                    .await
                    .expect("status poll bounded")
                    .is_ok(),
                );
            }
            assert!(
                pending[2],
                "the newest request was kept after evicting the /64's oldest"
            );
            assert_eq!(
                pending.iter().filter(|present| **present).count(),
                2,
                "the /64's cap is shared across pods: {pending:?}"
            );
        }

        /// A failed mint releases the one-time claim, and the next exchange
        /// succeeds; an eviction never removes an authorized request.
        #[allow(clippy::too_many_lines)] // failure, retry, and eviction in one scenario
        #[tokio::test]
        async fn ha_04_quick_connect_claim_releases_on_failure_and_eviction_keeps_authorized() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let test = server.migrated().await;
            let db = test.open().await;
            let user = Uuid::new_v4();
            let failing = FerrofinQuickConnect::new(
                Arc::new(FixedConfig { enabled: true }),
                Arc::new(FakeSessionManager {
                    fail: true,
                    ..FakeSessionManager::default()
                }),
            )
            .with_cluster(db.clone());
            let healthy = cluster_manager(&db);
            let initiated = failing
                .try_connect(&auth_from("10.9.9.20"))
                .await
                .expect("initiate");
            healthy
                .authorize_request(user, &initiated.code)
                .await
                .expect("authorize");
            assert!(
                failing
                    .get_authorized_request(initiated.secret.expose())
                    .await
                    .is_err()
            );
            let after_failure = row_by_code(&db, &initiated.code).await;
            assert_eq!(
                after_failure.claimed_at_ms, None,
                "a failed mint must release the claim"
            );
            let first = healthy
                .get_authorized_request(initiated.secret.expose())
                .await
                .expect("retry succeeds");
            assert_eq!(first.session.user_id, user);

            // One IP's pending cap evicts the oldest pending request, never an
            // authorized one.
            let limited = FerrofinQuickConnect::with_pending_limits(
                Arc::new(FixedConfig { enabled: true }),
                Arc::new(FakeSessionManager::default()),
                1,
                0,
            )
            .with_cluster(db.clone());
            let authorized = limited
                .try_connect(&auth_from("10.9.9.21"))
                .await
                .expect("authorized request");
            limited
                .authorize_request(user, &authorized.code)
                .await
                .expect("authorize before eviction");
            let pending = limited
                .try_connect(&auth_from("10.9.9.21"))
                .await
                .expect("pending request");
            let _newer = limited
                .try_connect(&auth_from("10.9.9.21"))
                .await
                .expect("evicts the pending request");
            assert!(
                limited
                    .check_request_status(pending.secret.expose())
                    .await
                    .is_err(),
                "the oldest pending request was evicted"
            );
            let kept = limited
                .get_authorized_request(authorized.secret.expose())
                .await
                .expect("authorized request survives eviction");
            assert_eq!(kept.session.user_id, user);
        }

        /// Two concurrent exchanges of one secret: exactly one claims it, and
        /// the second neither mints nor replays it.
        #[tokio::test]
        async fn ha_04_quick_connect_claim_is_one_time_under_concurrency() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let test = server.migrated().await;
            let db = test.open().await;
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let mgr = Arc::new(
                FerrofinQuickConnect::new(
                    Arc::new(FixedConfig { enabled: true }),
                    Arc::new(FakeSessionManager {
                        entered: Some(Arc::clone(&entered)),
                        release: Some(Arc::clone(&release)),
                        fail: false,
                    }),
                )
                .with_cluster(db.clone()),
            );
            let user = Uuid::new_v4();
            let initiated = mgr
                .try_connect(&auth_from("10.9.9.22"))
                .await
                .expect("initiate");
            mgr.authorize_request(user, &initiated.code)
                .await
                .expect("authorize");
            let secret = initiated.secret.expose().to_owned();
            let first = tokio::spawn({
                let mgr = Arc::clone(&mgr);
                let secret = secret.clone();
                async move { mgr.get_authorized_request(&secret).await }
            });
            entered.notified().await;
            let second =
                tokio::time::timeout(Duration::from_secs(5), mgr.get_authorized_request(&secret))
                    .await
                    .expect("the loser returns while the winner mints");
            assert!(
                matches!(second, Err(ServiceError::NotFound(_))),
                "the second claimant must lose: {second:?}"
            );
            release.notify_one();
            let first = first.await.expect("join").expect("first claim");
            assert_eq!(first.session.user_id, user);
        }
    }
}
