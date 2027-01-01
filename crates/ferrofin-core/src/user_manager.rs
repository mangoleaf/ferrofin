//! [`FerrofinUserManager`] — the concrete [`UserManager`] over `ferrofin-db`.
//!
//! Port of `Jellyfin.Server.Implementations.Users.UserManager`. User accounts
//! persist in the `Users` table with their sibling `Permissions` / `Preferences`
//! / `AccessSchedules` rows; the C# `User` OOP behavior (permission/preference
//! access, default seeding, parental schedule) lives in
//! [`crate::user_entity_ext`] and is reused here rather than reimplemented.
//!
//! Password hashing is delegated to the injected [`AuthenticationManager`]
//! providers (the built-in [`DefaultAuthenticationProvider`] plus the fallback
//! [`InvalidAuthProvider`]); this manager never touches crypto directly. The C#
//! login lock serializes authentication for each user; SQLite gives us one
//! writer connection, so an operation whose guard reads run **inside** its
//! writing transaction is already atomic against every other writer. That is
//! load-bearing rather than incidental — a guard evaluated on the *read* pool
//! and acted on through the *writer* pool is a check-then-act, and the
//! last-user / last-admin / duplicate-name guards below are all written in the
//! transaction that acts on them for exactly that reason. A committed rename
//! or policy save publishes `UserUpdated` on the event bus
//! ([`with_events`](FerrofinUserManager::with_events)), as upstream's
//! `RenameUser` and `UpdatePolicyAsync` publish `UserUpdatedEventArgs`; its
//! consumers are in [`crate::user_updated`].
//!
//! Faithful port simplifications, each flagged:
//! - `authenticate_user` shares the configured network policy with HTTP auth,
//!   and enforces disabled accounts, remote access, lockout and access schedules.
//! - `get_user_dto` assembles the full [`UserDto`]
//!   (policy + configuration) from the `Users` row and its
//!   `Permissions`/`Preferences`/`AccessSchedules`, including the profile-image
//!   cache tag when an image processor is attached.
//! - `update_policy` persists the flat `Users` columns, permissions, list-valued
//!   preferences, and access schedules in one transaction.

use ferrofin_util::directory_path::DirectoryPath;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, RwLock, Weak};

use async_trait::async_trait;
use ferrofin_db::Database;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::enums::{PermissionKind, PreferenceKind};
use ferrofin_db::sql;
use ferrofin_db::store::{datetime_to_db, guid_to_db, opt_datetime_to_db};
use ferrofin_model::configuration::{SubtitlePlaybackMode, UserConfiguration};
use ferrofin_model::data::UnratedItem;
use ferrofin_model::dto::{NameIdPair, UserDto};
use ferrofin_model::users::{
    ForgotPasswordResult, PinRedeemResult, SyncPlayUserAccessType, UserPolicy,
};
use ferrofin_util::string_extensions::upper_invariant;
use uuid::Uuid;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::{USER_CREATED, USER_DELETED, USER_LOCKED_OUT, USER_PASSWORD_CHANGED};
use ferrofin_traits::library::{
    AdminFlagOutcome, ExternalUserSetup, PolicyGuardState, PolicySaved, UserManager,
    policy_update_refusal,
};
use ferrofin_traits::security::{AuthenticationManager, PasswordResetManager};

use crate::auth_providers::{
    DEFAULT_AUTH_PROVIDER_ID, DefaultAuthenticationProvider, InvalidAuthProvider,
};
use crate::db_error::db_err;
use crate::password_reset::{DEFAULT_PASSWORD_RESET_PROVIDER_NAME, DefaultPasswordResetProvider};
use crate::user_entity_ext::{
    has_permission, is_parental_schedule_allowed, seed_defaults, set_permission_tx,
    set_preference_tx,
};

/// The C# type name of the default password-reset provider, stored on
/// `User.PasswordResetProviderId` for a freshly created user. The built-in
/// recovery workflow is served by the API and is the only registered choice.
pub const DEFAULT_PASSWORD_RESET_PROVIDER_ID: &str =
    "Jellyfin.Server.Implementations.Users.DefaultPasswordResetProvider";

/// The one message every failed username/password login answers with
/// (`UserManager.AuthenticateUser` and `SessionManager` both throw it,
/// v12.4), whether the username was unknown or the password wrong, so the
/// response does not tell a caller which usernames exist.
pub(crate) const INVALID_CREDENTIALS_MESSAGE: &str = "Invalid username or password entered.";

/// The default username assigned during first-run bootstrap when the host user
/// name is unusable (C# `"MyJellyfinUser"`).
const DEFAULT_BOOTSTRAP_USERNAME: &str = "MyJellyfinUser";

/// The permissions `InitializeAsync` grants the first-run user
/// (`UserManager.cs:765-767`).
const BOOTSTRAP_PERMISSIONS: &[PermissionKind] = &[
    PermissionKind::IsAdministrator,
    PermissionKind::EnableContentDeletion,
    PermissionKind::EnableRemoteControlOfOtherUsers,
];

type LoginLocks = Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>;

mod login_backoff;
mod user_repository;

pub use login_backoff::LoginBackoffSettings;

/// The concrete user manager.
///
/// Holds the registered [`AuthenticationManager`] providers by shared reference
/// so the composition root can supply LDAP/other backends alongside the
/// built-in default, those of compiled-in extensions joining late
/// ([`set_extension_providers`](Self::set_extension_providers)). A provider
/// is stored and selected by its [`id`](AuthenticationManager::id) and shown
/// by its [`name`](AuthenticationManager::name). The built-in
/// [`DefaultAuthenticationProvider`] is kept
/// separately for its password-hash formatting helper (which is not on the
/// object-safe trait).
#[derive(Clone)]
pub struct FerrofinUserManager {
    db: Database,
    login_locks: Arc<LoginLocks>,
    /// Ferrofin's login backoff, shared by every clone.
    login_backoff: Arc<login_backoff::LoginBackoff>,
    network: Option<Arc<RwLock<ferrofin_networking::NetworkManager>>>,
    default_provider: DefaultAuthenticationProvider,
    invalid_provider: InvalidAuthProvider,
    providers: Vec<Arc<dyn AuthenticationManager>>,
    /// The providers compiled-in extensions contribute, consulted after
    /// [`providers`](Self::providers). The manager is built long before the
    /// extensions are, so the composition root fills this once they are
    /// wired ([`set_extension_providers`](Self::set_extension_providers)).
    /// It is behind an `Arc` so every clone of the manager sees that fill.
    extension_providers: Arc<OnceLock<Vec<Arc<dyn AuthenticationManager>>>>,
    /// The password-reset providers compiled-in extensions contribute,
    /// offered after the built-in PIN-file provider. Filled once, like
    /// [`extension_providers`](Self::extension_providers)
    /// ([`set_extension_reset_providers`](Self::set_extension_reset_providers)).
    extension_reset_providers: Arc<OnceLock<Vec<Arc<dyn PasswordResetManager>>>>,
    /// Where the built-in provider writes its PIN files: upstream's
    /// `ProgramDataPath`. Set by the composition root
    /// ([`with_password_reset_dir`](Self::with_password_reset_dir)); `None`
    /// fails a request to issue one.
    password_reset_dir: Option<std::path::PathBuf>,
    /// Serializes the built-in provider's PIN-file work (issuing a file, and
    /// redeeming one through the password save), so two redemptions of one PIN
    /// reset the password once. Only that provider takes it: another provider
    /// never waits on it. Shared by every clone.
    password_reset_lock: Arc<tokio::sync::Mutex<()>>,
    /// This server's stable id, stamped onto every [`UserDto.ServerId`] when the
    /// caller does not supply one. The web client keys its per-server api-client
    /// on it and throws (`getApiClient(null)`) if it is missing. Set by the
    /// composition root via [`with_server_id`](FerrofinUserManager::with_server_id);
    /// `None` in tests (which then omit `ServerId`, the prior behaviour).
    server_id: Option<String>,
    /// Optional activity-log seam: a lockout is recorded as a dashboard Alert
    /// (port of upstream's `UserLockedOutLogger`). `None` in tests.
    activity: Option<Arc<dyn ferrofin_traits::activity::ActivityManager>>,
    /// The activity entries' text, in the server UI culture. `en-US` until
    /// [`with_localization`](FerrofinUserManager::with_localization) sets it.
    localization: Arc<dyn ferrofin_traits::localization::LocalizationManager>,
    /// Where a rename or a policy save is announced
    /// ([`USER_UPDATED_EVENT`](crate::user_updated::USER_UPDATED_EVENT)).
    /// `None` in tests, which then announce nothing.
    events: Option<Arc<dyn ferrofin_traits::events::EventManager>>,
    /// Server configuration, read to resolve a user's cast receiver against
    /// the configured applications (upstream does this at DTO time). `None`
    /// in tests, which then echo the stored value.
    config: Option<Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>>,
    /// The shared token-resolution cache — cleared on every user mutation
    /// (update/delete, password, policy, configuration) so cached auth can
    /// never outlive a change to what it authorizes.
    auth_cache: Arc<crate::auth_cache::AuthCache>,
    /// The directory user profile images are written under — upstream's
    /// `UserConfigurationDirectoryPath` (`{dir}/{Username}/profile{ext}`). Set by
    /// the composition root; `None` rejects uploads until a directory is configured.
    profile_image_dir: Option<DirectoryPath>,
    image_processor: Option<Arc<dyn ferrofin_traits::drawing::ImageProcessor>>,
}

impl std::fmt::Debug for FerrofinUserManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinUserManager")
            .field("provider_count", &self.registered_providers().count())
            .finish_non_exhaustive()
    }
}

impl FerrofinUserManager {
    /// After a committed write to user rows: drops every cached token
    /// resolution and every user's cached policy rows
    /// ([`Database::invalidate_all_user_policies`]).
    fn users_changed(&self) {
        self.auth_cache.clear();
        self.db.invalidate_all_user_policies();
    }

    /// After a committed write to `user_id`'s rows alone.
    fn user_changed(&self, user_id: &str) {
        self.auth_cache.invalidate_user(user_id);
        self.db.invalidate_user_policy(user_id);
    }

    /// Creates a user manager over the given database with only the built-in
    /// [`DefaultAuthenticationProvider`] registered.
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self::with_providers(db, Vec::new())
    }

    /// Weak entries retain only active/waiting login locks, not every username
    /// ever presented. Clones of this manager share the same lock registry.
    fn login_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .login_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        let entry = locks.entry(key.to_owned()).or_default();
        if let Some(lock) = entry.upgrade() {
            lock
        } else {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            *entry = Arc::downgrade(&lock);
            lock
        }
    }

    /// Every registered provider in the order sign-in consults them (C#
    /// `_authenticationProviders`, the built-in types before the plugins'): the
    /// built-in default, any [`with_providers`](Self::with_providers) extras,
    /// then the extensions' ([`set_extension_providers`](Self::set_extension_providers)).
    fn registered_providers(&self) -> impl Iterator<Item = &dyn AuthenticationManager> {
        self.providers
            .iter()
            .chain(self.extension_providers.get().into_iter().flatten())
            .map(Arc::as_ref)
    }

    /// Enabled providers selected by the saved ID; an unknown ID fails closed.
    ///
    /// The id is matched before `is_enabled` is asked, the reverse of C#'s
    /// `Where(IsEnabled)` then `Where(id)`, with the same result: a provider
    /// another user's sign-in never selects is not consulted, so an extension
    /// provider whose `is_enabled` fails cannot fail a local account's sign-in.
    ///
    /// When nothing matches, the invalid provider stands in, and a warning
    /// names the user and the saved id as upstream's does. That covers a sign-in
    /// and a password change alike.
    async fn authentication_providers_for(
        &self,
        user: Option<&UserEntity>,
    ) -> Result<Vec<&dyn AuthenticationManager>, ServiceError> {
        let wanted = user
            .map(|u| u.authentication_provider_id.as_str())
            .filter(|id| !id.is_empty());
        let mut candidates: Vec<&dyn AuthenticationManager> = Vec::new();
        for provider in self.registered_providers() {
            if wanted.is_none_or(|id| provider.id().eq_ignore_ascii_case(id))
                && provider.is_enabled().await?
            {
                candidates.push(provider);
            }
        }
        if candidates.is_empty() {
            tracing::warn!(
                username = user.map(|u| tracing::field::display(&u.username)),
                user_id = user.map(|u| tracing::field::display(&u.id)),
                // Saved text an administrator or an adopted database supplied:
                // Debug escapes it (LOGGING.md, rule 6).
                authentication_provider_id = wanted.map(tracing::field::debug),
                "the user's saved authentication provider is missing or disabled; assigning \
                 the invalid provider, which refuses every sign-in and ignores a password \
                 change, until this is corrected"
            );
            candidates.push(&self.invalid_provider);
        }
        Ok(candidates)
    }

    /// Providers may update an existing user or provision one under a canonical
    /// username. Reload their changes before evaluating the resulting policy.
    async fn authenticate_with_providers(
        &self,
        username: &str,
        password: &str,
        user: Option<UserEntity>,
    ) -> Result<(Option<UserEntity>, bool), ServiceError> {
        for provider in self.authentication_providers_for(user.as_ref()).await? {
            let result = match provider
                .authenticate(username, password, user.as_ref())
                .await
            {
                Ok(result) => result,
                Err(ServiceError::Unauthorized(_)) => continue,
                Err(error) => return Err(error),
            };
            let id = provider.id();
            let mut resolved = if let Some(user) = &user {
                self.fetch_user(
                    Uuid::parse_str(&user.id)
                        .map_err(|error| ServiceError::backend(error.to_string()))?,
                )
                .await?
            } else if id != DEFAULT_AUTH_PROVIDER_ID {
                self.get_user_by_name(&result.username).await?
            } else {
                None
            };
            if user.is_none()
                && let Some(new_user) = &resolved
                && let Some(policy) = provider.new_user_policy()
            {
                let uid = Uuid::parse_str(&new_user.id)
                    .map_err(|error| ServiceError::backend(error.to_string()))?;
                self.update_policy(uid, &policy).await?;
                resolved = self.fetch_user(uid).await?;
            }
            if let Some(user) = &mut resolved
                && !user.authentication_provider_id.eq_ignore_ascii_case(id)
            {
                user_repository::set_authentication_provider(self.db.writer(), &user.id, id)
                    .await
                    .map_err(db_err)?;
                id.clone_into(&mut user.authentication_provider_id);
                self.users_changed();
            }
            // After the new-user policy, so the provider's flag is the last word.
            // As upstream's LDAP plugin sets it inside `Authenticate`, this
            // comes before the disabled, remote-access and schedule checks.
            if let Some(administrator) = result.administrator
                && let Some(user) = &resolved
            {
                let uid = Uuid::parse_str(&user.id)
                    .map_err(|error| ServiceError::backend(error.to_string()))?;
                self.apply_external_administrator(uid, administrator)
                    .await?;
            }
            return Ok((resolved, true));
        }
        Ok((user, false))
    }

    /// Records a failed login: increments the invalid-attempt counter, locks the
    /// account out once the threshold is hit, and logs the security-audit `warn!`
    /// lines (never the attempted password). An account whose provider never
    /// counts its refusals ([`AuthenticationManager::counts_failed_passwords`],
    /// read whether the provider is enabled or not) only gets the `warn!`.
    async fn record_login_failure(&self, user: &UserEntity) -> Result<(), ServiceError> {
        if self.registered_providers().any(|provider| {
            !provider.counts_failed_passwords()
                && provider
                    .id()
                    .eq_ignore_ascii_case(&user.authentication_provider_id)
        }) {
            tracing::warn!(
                username = %user.username,
                user_id = %user.id,
                reason = "no_password_account",
                "login failed"
            );
            return Ok(());
        }
        // Count the failure and lock the account out once the threshold is
        // reached (C# increments then disables).
        let attempts = user.invalid_login_attempt_count + 1;
        if user
            .login_attempts_before_lockout
            .is_some_and(|max| attempts >= max)
        {
            user_repository::lock_out(self.db.writer(), &user.id)
                .await
                .map_err(db_err)?;
            // A locked-out account's cached auth must not outlive the lock.
            self.users_changed();
            tracing::warn!(
                username = %user.username,
                user_id = %user.id,
                attempts,
                "account locked out after repeated failed logins"
            );
            // The admin needs to see this without reading the server log.
            if let Some(activity) = &self.activity
                && let Err(error) = activity
                    .create_entry(ferrofin_traits::activity::ActivityLogCreate {
                        name: self
                            .localization
                            .format_server_localized("UserLockedOutWithName", &[&user.username]),
                        type_: "UserLockedOut".to_owned(),
                        user_id: Uuid::parse_str(&user.id).ok(),
                        severity: ferrofin_model::activity::LogLevel::Error,
                        ..Default::default()
                    })
                    .await
            {
                tracing::warn!(user_id = %user.id, %error, "could not record the lockout in the activity log");
            }
            self.announce_account(USER_LOCKED_OUT, user).await;
        }
        sql::query(r#"UPDATE "Users" SET "InvalidLoginAttemptCount" = ?2 WHERE "Id" = ?1"#)
            .bind(&user.id)
            .bind(attempts)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        // Only this user's row changed (a lockout cleared everything above);
        // a wholesale clear here would let a stream of wrong passwords for one
        // account keep every other user's cached auth cold.
        self.user_changed(&user.id);
        tracing::warn!(
            username = %user.username,
            user_id = %user.id,
            reason = "bad_password",
            "login failed"
        );
        Ok(())
    }

    /// Creates a user manager with additional pluggable authentication providers
    /// (e.g. LDAP), which are consulted after the built-in default.
    #[must_use]
    pub fn with_providers(db: Database, extra: Vec<Arc<dyn AuthenticationManager>>) -> Self {
        let mut providers: Vec<Arc<dyn AuthenticationManager>> =
            vec![Arc::new(DefaultAuthenticationProvider::new())];
        providers.extend(extra);
        Self {
            db,
            login_locks: Arc::new(Mutex::new(HashMap::new())),
            login_backoff: Arc::new(login_backoff::LoginBackoff::new(
                LoginBackoffSettings::DEFAULT,
            )),
            network: None,
            default_provider: DefaultAuthenticationProvider::new(),
            invalid_provider: InvalidAuthProvider::new(),
            providers,
            extension_providers: Arc::default(),
            extension_reset_providers: Arc::default(),
            password_reset_dir: None,
            password_reset_lock: Arc::default(),
            server_id: None,
            activity: None,
            localization: Arc::new(crate::localization_manager::LocalizationManager::default()),
            events: None,
            config: None,
            profile_image_dir: None,
            image_processor: None,
            auth_cache: Arc::new(crate::auth_cache::AuthCache::default()),
        }
    }

    /// Registers the authentication providers compiled-in extensions
    /// contribute, consulted after the built-in default and any
    /// [`with_providers`](Self::with_providers) extras, in the order given.
    ///
    /// Called once by the composition root after the extensions are wired:
    /// the manager exists long before they do. Every clone of this manager,
    /// earlier or later, sees the providers. A second call is a no-op and
    /// logs a warning.
    ///
    /// A provider may hold the user manager it is registered with, a
    /// reference cycle. Both live for the whole process, so it is never freed,
    /// which is harmless.
    pub fn set_extension_providers(&self, providers: Vec<Arc<dyn AuthenticationManager>>) {
        if self.extension_providers.set(providers).is_err() {
            tracing::warn!("extension authentication providers were already registered; ignoring");
        }
    }

    /// Registers the password-reset providers compiled-in extensions
    /// contribute, offered after the built-in PIN-file provider, in the order
    /// given. Called once by the composition root with
    /// [`set_extension_providers`](Self::set_extension_providers); every clone
    /// sees them, and a second call is a no-op that logs a warning.
    pub fn set_extension_reset_providers(&self, providers: Vec<Arc<dyn PasswordResetManager>>) {
        if self.extension_reset_providers.set(providers).is_err() {
            tracing::warn!("extension password-reset providers were already registered; ignoring");
        }
    }

    /// Sets the directory the built-in password-reset provider writes its PIN
    /// files to: upstream's `ProgramDataPath`. Called once by the composition
    /// root.
    #[must_use]
    pub fn with_password_reset_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.password_reset_dir = Some(dir.into());
        self
    }

    /// The directory the built-in password-reset provider writes its PIN
    /// files to, once [`with_password_reset_dir`](Self::with_password_reset_dir)
    /// set it.
    pub(crate) fn password_reset_dir(&self) -> Option<&std::path::Path> {
        self.password_reset_dir.as_deref()
    }

    /// The lock the built-in password-reset provider holds across its PIN-file
    /// work.
    pub(crate) fn password_reset_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.password_reset_lock
    }

    /// Writes the dashboard's "Password has been changed" entry (upstream's
    /// `UserPasswordChangedLogger`, which every `ChangePassword` raises). A
    /// failed write is not the password change's failure.
    async fn log_password_changed(&self, user_id: Uuid, username: &str) {
        if let Some(activity) = &self.activity
            && let Err(error) = activity
                .create_entry(ferrofin_traits::activity::ActivityLogCreate {
                    name: self
                        .localization
                        .format_server_localized("UserPasswordChangedWithName", &[username]),
                    type_: "UserPasswordChanged".to_owned(),
                    user_id: Some(user_id),
                    ..Default::default()
                })
                .await
        {
            // Warn, not error: its volume follows the request rate.
            tracing::warn!(%error, %user_id, activity_type = "UserPasswordChanged", "could not write the activity entry");
        }
    }

    /// The password-reset providers compiled-in extensions registered, in
    /// order. The built-in PIN-file provider comes before them and is built
    /// per request ([`DefaultPasswordResetProvider`]).
    fn extension_reset_providers(&self) -> impl Iterator<Item = &dyn PasswordResetManager> {
        self.extension_reset_providers
            .get()
            .into_iter()
            .flatten()
            .map(Arc::as_ref)
    }

    /// The provider a forgotten-password request for `user` goes to (C#
    /// `GetPasswordResetProvider(User)`): no user gets the built-in provider,
    /// and a user gets the first enabled provider whose id their saved
    /// `PasswordResetProviderId` names (case-insensitive), any enabled one when
    /// it is blank, or the built-in provider when none matches.
    async fn password_reset_provider_for<'a>(
        &'a self,
        user: Option<&UserEntity>,
        default: &'a DefaultPasswordResetProvider<'a>,
    ) -> Result<&'a dyn PasswordResetManager, ServiceError> {
        let Some(user) = user else {
            return Ok(default);
        };
        let wanted = Some(user.password_reset_provider_id.as_str()).filter(|id| !id.is_empty());
        let providers = std::iter::once(default as &dyn PasswordResetManager)
            .chain(self.extension_reset_providers());
        for provider in providers {
            if wanted.is_none_or(|id| provider.id().eq_ignore_ascii_case(id))
                && provider.is_enabled().await?
            {
                return Ok(provider);
            }
        }
        Ok(default)
    }

    /// Offers `pin` to each provider in turn and answers the first that
    /// redeems it (C# `RedeemPasswordResetPin`). A provider's error stops the
    /// redemption, as upstream's exception does. When none redeems it, the
    /// answer is upstream's: its built-in provider throws
    /// `ResourceNotFoundException`, a `404`.
    async fn redeem_with(
        providers: &[&dyn PasswordResetManager],
        pin: &str,
    ) -> Result<PinRedeemResult, ServiceError> {
        for provider in providers {
            let result = provider.redeem_password_reset_pin(pin).await?;
            if result.success {
                return Ok(result);
            }
        }
        Err(ServiceError::not_found(
            "no matching password reset request",
        ))
    }

    /// Shares the live network policy used by HTTP authorization and trusted
    /// proxy resolution, so saved LAN definitions also govern password login.
    #[must_use]
    pub fn with_network(
        mut self,
        network: Arc<RwLock<ferrofin_networking::NetworkManager>>,
    ) -> Self {
        self.network = Some(network);
        self
    }

    fn is_local_client(&self, remote: &str) -> bool {
        static DEFAULT_NETWORK: LazyLock<ferrofin_networking::NetworkManager> =
            LazyLock::new(|| {
                ferrofin_networking::NetworkManager::live(
                    ferrofin_networking::NetworkConfiguration::default(),
                    Arc::new(ferrofin_networking::TracingLogger),
                )
            });
        match &self.network {
            Some(network) => network
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .is_in_local_network_str(remote),
            None => DEFAULT_NETWORK.is_in_local_network_str(remote),
        }
    }

    /// Attaches the image processor used to advertise profile images in user DTOs.
    #[must_use]
    pub fn with_image_processor(
        mut self,
        processor: Arc<dyn ferrofin_traits::drawing::ImageProcessor>,
    ) -> Self {
        self.image_processor = Some(processor);
        self
    }

    /// Attaches the server configuration, used to resolve each user's cast
    /// receiver id against the configured receiver applications.
    #[must_use]
    pub fn with_configuration(
        mut self,
        config: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
    ) -> Self {
        self.config = Some(config);
        self
    }

    /// Resolves the `CastReceiverId` a user DTO reports.
    ///
    /// Port of `UserManager.GetUserDto`: an empty stored value (the norm — a
    /// user only persists one after explicitly choosing it, and an adopted
    /// Jellyfin database leaves it null) resolves to the FIRST configured
    /// receiver application, as does a stored value no longer in the list.
    /// jellyfin-web refuses to initialize the Cast SDK when this is empty
    /// ("Not initializing chromecast: CastReceiverId is undefined") — the cast
    /// menu then lists no devices at all.
    async fn resolve_cast_receiver_id(&self, stored: Option<String>) -> Option<String> {
        let Some(config) = &self.config else {
            return stored;
        };
        let Ok(configured) = config.configuration().await else {
            return stored;
        };
        let apps = &configured.cast_receiver_applications;
        let stored = stored.filter(|s| !s.is_empty());
        stored
            .filter(|id| apps.iter().any(|app| app.id == *id))
            .or_else(|| apps.first().map(|app| app.id.clone()))
    }

    /// The `CastReceiverId` a configuration save stores, `None` to keep the
    /// stored one. Port of `UpdateConfigurationAsync`: only a non-empty id
    /// naming a configured receiver application (ordinal) is taken. Without a
    /// configuration seam there is no list to check, and the id is taken as
    /// [`Self::resolve_cast_receiver_id`] echoes it.
    async fn accepted_cast_receiver_id<'a>(&self, sent: Option<&'a str>) -> Option<&'a str> {
        let sent = sent.filter(|id| !id.is_empty())?;
        let Some(config) = &self.config else {
            return Some(sent);
        };
        let configured = config.configuration().await.ok()?;
        configured
            .cast_receiver_applications
            .iter()
            .any(|app| app.id == sent)
            .then_some(sent)
    }

    /// Admits a login attempt to the login backoff: how long it waits, or
    /// `None` when its address is refused. Unknown names are paced like known
    /// ones, folded as the lookup folds them, which keeps the backoff from
    /// telling the two apart.
    fn admit_login(
        &self,
        user: Option<&UserEntity>,
        username: &str,
        remote_endpoint: &str,
    ) -> Option<(std::time::Duration, login_backoff::Attempt<'_>)> {
        let user_id = user.map(|user| user.id.as_str());
        let account = login_backoff::account_key(user_id, username);
        let who = login_backoff::Who {
            account: &account,
            user_id,
            username,
            address: (!remote_endpoint.is_empty()).then_some(remote_endpoint),
        };
        let admitted = self.login_backoff.admit(&who, std::time::Instant::now());
        if admitted.is_none() {
            tracing::debug!(
                username = ?username,
                remote_ip = remote_endpoint,
                reason = "backoff",
                "login refused by the login backoff"
            );
        }
        admitted
    }

    /// Sets the login backoff (`login_backoff_*`; [`LoginBackoffSettings::DEFAULT`]
    /// until the composition root calls this).
    #[must_use]
    pub fn with_login_backoff(mut self, settings: LoginBackoffSettings) -> Self {
        self.login_backoff = Arc::new(login_backoff::LoginBackoff::new(settings));
        self
    }

    /// Attaches the activity-log seam so an account lockout is recorded as a
    /// dashboard Alert.
    #[must_use]
    pub fn with_activity(
        mut self,
        activity: Arc<dyn ferrofin_traits::activity::ActivityManager>,
    ) -> Self {
        self.activity = Some(activity);
        self
    }

    /// Writes the activity entries in the server UI culture this localizer
    /// reads, as upstream's loggers do through `GetServerLocalizedString`.
    #[must_use]
    pub fn with_localization(
        mut self,
        localization: Arc<dyn ferrofin_traits::localization::LocalizationManager>,
    ) -> Self {
        self.localization = localization;
        self
    }

    /// Attaches the event bus a committed rename or policy save is announced
    /// on, so its consumers ([`crate::user_updated::subscribe`]) run whoever
    /// called the manager.
    #[must_use]
    pub fn with_events(mut self, events: Arc<dyn ferrofin_traits::events::EventManager>) -> Self {
        self.events = Some(events);
        self
    }

    /// Publishes [`USER_UPDATED_EVENT`](crate::user_updated::USER_UPDATED_EVENT)
    /// for `user_id`, after a committed rename or policy save: upstream's
    /// `PublishAsync(new UserUpdatedEventArgs(user))` and `OnUserUpdated`.
    /// The bus logs a failing consumer and goes on, so this never fails the
    /// save it follows. A save calls it after releasing its own login lock,
    /// as upstream raises the event once `_userLock` is released; the
    /// consumers take no login lock, so the sign-in path may hold its own.
    async fn announce_user_updated(&self, user_id: Uuid) {
        let Some(events) = &self.events else {
            return;
        };
        if let Ok(payload) = serde_json::to_string(&user_id)
            && let Err(error) = events
                .publish(crate::user_updated::USER_UPDATED_EVENT, &payload)
                .await
        {
            tracing::debug!(user_id = %user_id, %error, "could not announce the user update");
        }
    }

    /// Publishes `event`, one of the account events of
    /// [`ferrofin_traits::events`], for the account of `user`.
    async fn announce_account(&self, event: &str, user: &UserEntity) {
        if let Some(events) = &self.events {
            let payload = serde_json::json!({
                "UserId": Uuid::parse_str(&user.id).ok(),
                "UserName": user.username,
            });
            let _ = events.publish(event, &payload.to_string()).await;
        }
    }

    /// Installs the shared [`crate::auth_cache::AuthCache`] (composition root
    /// only) — must be the instance the authorization context reads through.
    #[must_use]
    pub fn with_auth_cache(mut self, auth_cache: Arc<crate::auth_cache::AuthCache>) -> Self {
        self.auth_cache = auth_cache;
        self
    }

    /// Sets the directory user profile images are stored under (the user
    /// configuration directory, `{config}/users`), enabling
    /// [`save_profile_image`](ferrofin_traits::library::UserManager::save_profile_image).
    #[must_use]
    pub fn with_profile_image_dir(mut self, dir: impl Into<DirectoryPath>) -> Self {
        self.profile_image_dir = Some(dir.into());
        self
    }

    /// Sets this server's stable id, stamped onto every produced [`UserDto`] whose
    /// caller passes no explicit `server_id`. Called once by the composition root.
    #[must_use]
    pub fn with_server_id(mut self, server_id: impl Into<String>) -> Self {
        self.server_id = Some(server_id.into());
        self
    }

    /// Fetches a user row by id from any executor, or `None`.
    ///
    /// Executor-generic so a guard that must not be overtaken can read it from
    /// the *writing* transaction rather than the read pool.
    async fn fetch_user_on<'e, E>(executor: E, id: Uuid) -> Result<Option<UserEntity>, ServiceError>
    where
        E: sql::Executor<'e>,
    {
        sql::query_as::<UserEntity>(r#"SELECT * FROM "Users" WHERE "Id" = ?1 LIMIT 1"#)
            .bind(guid_to_db(id))
            .fetch_optional(executor)
            .await
            .map_err(db_err)
    }

    /// Moves a user's profile image from `{dir}/{old_name}/` to `{dir}/{new_name}/`
    /// and rebases its `ImageInfos` row on `conn` (the rename's transaction). An
    /// image stored anywhere else (an adopted path, the earlier
    /// `{metadata}/users/{id}/` layout) stays put. Returns `(from, to)` when a file
    /// moved, so the caller can move it back if the transaction fails.
    async fn move_profile_image_on(
        &self,
        conn: &mut sql::Conn<'_>,
        user_id: Uuid,
        old_name: &str,
        new_name: &str,
    ) -> Result<Option<(std::path::PathBuf, std::path::PathBuf)>, ServiceError> {
        let Some(base) = &self.profile_image_dir else {
            return Ok(None);
        };
        let base = base.resolve();
        let user_id = guid_to_db(user_id);
        let image = user_repository::profile_image(&mut *conn, &user_id)
            .await
            .map_err(db_err)?;
        let Some(from) = image.map(|i| std::path::PathBuf::from(i.path)) else {
            return Ok(None);
        };
        let Some(file_name) = from
            .file_name()
            .filter(|_| from.parent() == Some(base.join(old_name).as_path()))
        else {
            return Ok(None);
        };
        let to_dir = base.join(new_name);
        let to = to_dir.join(file_name);
        user_repository::set_profile_image_path(&mut *conn, &user_id, &to.to_string_lossy())
            .await
            .map_err(db_err)?;
        tokio::fs::create_dir_all(&to_dir)
            .await
            .map_err(|e| ServiceError::backend(format!("create profile-image dir: {e}")))?;
        match tokio::fs::rename(&from, &to).await {
            Ok(()) => Ok(Some((from, to))),
            // The row named a missing file; it now names the new home instead.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ServiceError::backend(format!("move profile image: {e}"))),
        }
    }

    /// Fetches a user row by id, or `None`.
    async fn fetch_user(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        Self::fetch_user_on(self.db.pool(), id).await
    }

    /// Fetches a user row by id or returns [`ServiceError::NotFound`].
    async fn require_user(&self, id: Uuid) -> Result<UserEntity, ServiceError> {
        self.fetch_user(id)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("user {id}")))
    }

    /// The id of the user holding `name` (case-insensitively), ignoring
    /// `exclude` when given — the duplicate-name guard shared by create and
    /// rename, both of which run it inside their writing transaction because
    /// `IX_Users_Username` is UNIQUE and losing that race is a `500`.
    async fn user_id_by_name_on<'e, E>(
        executor: E,
        name: &str,
        exclude: Option<String>,
    ) -> Result<Option<String>, ServiceError>
    where
        E: sql::Executor<'e>,
    {
        // 12.0 `UserManager` (`RenameUser` :185, `CreateUserInternalAsync`
        // :348): an exact match on `NormalizedUsername` against the
        // `ToUpperInvariant` of the candidate — the same key the unique index
        // guards, so a case-variant of an existing name is caught here (a
        // `400`) instead of by the index (a `500`).
        //
        // `IS NOT` (not `!=`): with no exclusion the bind is NULL, and
        // `"Id" != NULL` is NULL — i.e. matches nothing — where
        // `"Id" IS NOT NULL` is the intended "no exclusion".
        sql::query_scalar(
            r#"SELECT "Id" FROM "Users"
               WHERE "NormalizedUsername" = ?1 AND "Id" IS NOT ?2 LIMIT 1"#,
        )
        .bind(upper_invariant(name))
        .bind(exclude)
        .fetch_optional(executor)
        .await
        .map_err(db_err)
    }

    /// The count of user rows, from any executor.
    async fn user_count_on<'e, E>(executor: E) -> Result<i64, ServiceError>
    where
        E: sql::Executor<'e>,
    {
        sql::query_scalar::<i64>(r#"SELECT COUNT(*) FROM "Users""#)
            .fetch_one(executor)
            .await
            .map_err(db_err)
    }

    /// The count of user rows.
    async fn user_count(&self) -> Result<i64, ServiceError> {
        Self::user_count_on(self.db.pool()).await
    }

    /// The count of administrator users, from any executor (C# admin-deletion
    /// guard).
    async fn admin_count_on<'e, E>(executor: E) -> Result<i64, ServiceError>
    where
        E: sql::Executor<'e>,
    {
        sql::query_scalar::<i64>(
            r#"SELECT COUNT(*) FROM "Users" u
               WHERE EXISTS (
                   SELECT 1 FROM "Permissions" p
                   WHERE p."UserId" = u."Id" AND p."Kind" = ?1 AND p."Value" = 1
               )"#,
        )
        .bind(i32::from(PermissionKind::IsAdministrator))
        .fetch_one(executor)
        .await
        .map_err(db_err)
    }

    /// Port of `UserManager.UpdatePolicyAsync`: the `Users` columns, every
    /// permission flag, the access schedules (replaced wholesale) and the
    /// list-valued preferences the policy carries, in one transaction.
    ///
    /// With `guarded`, `UserController.UpdateUserPolicy`'s guards
    /// ([`policy_update_refusal`]) are read inside that transaction first, as
    /// `delete_user`'s are: they are invariants over every user, and read from
    /// the pool they were a check-then-act, so two administrators demoting or
    /// disabling each other at once could both pass and leave the server with
    /// no administrator or no enabled user. The single writer connection makes
    /// the in-transaction read unovertakeable. Upstream has the same race.
    async fn save_policy(
        &self,
        user_id: Uuid,
        policy: &UserPolicy,
        guarded: bool,
    ) -> Result<PolicySaved, ServiceError> {
        let id = guid_to_db(user_id);
        let login_lock = self.login_lock(&id);
        let login_guard = login_lock.lock().await;
        self.require_user(user_id).await?;

        // "The default number of login attempts is 3, but for some god forsaken
        // reason it's sent to the server as 0": -1 → unlimited (NULL), 0 → 3.
        let max_login_attempts: Option<i64> = match policy.login_attempts_before_lockout {
            -1 => None,
            0 => Some(3),
            n => Some(i64::from(n)),
        };

        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let was_disabled = has_permission(&mut *tx, &id, PermissionKind::IsDisabled).await?;
        if guarded {
            let state = PolicyGuardState {
                was_administrator: has_permission(&mut *tx, &id, PermissionKind::IsAdministrator)
                    .await?,
                was_disabled,
                administrators: Self::admin_count_on(&mut *tx).await?,
                enabled_users: user_repository::enabled_count(&mut *tx)
                    .await
                    .map_err(db_err)?,
            };
            if let Some(refusal) = policy_update_refusal(state, policy) {
                return Err(ServiceError::Forbidden(refusal.to_owned()));
            }
        }
        sql::query(
            r#"UPDATE "Users" SET
                "MaxActiveSessions" = ?2, "MaxParentalRatingScore" = ?3,
                "MaxParentalRatingSubScore" = ?4, "LoginAttemptsBeforeLockout" = ?5,
                "EnableUserPreferenceAccess" = ?6, "InvalidLoginAttemptCount" = ?7,
                "RemoteClientBitrateLimit" = ?8, "AuthenticationProviderId" = ?9,
                "PasswordResetProviderId" = ?10, "SyncPlayAccess" = ?11,
                "RowVersion" = "RowVersion" + 1
               WHERE "Id" = ?1"#,
        )
        .bind(&id)
        .bind(i64::from(policy.max_active_sessions))
        .bind(policy.max_parental_rating.map(i64::from))
        .bind(policy.max_parental_sub_rating.map(i64::from))
        .bind(max_login_attempts)
        .bind(policy.enable_user_preference_access)
        .bind(i64::from(policy.invalid_login_attempt_count))
        .bind(i64::from(policy.remote_client_bitrate_limit))
        .bind(&policy.authentication_provider_id)
        .bind(&policy.password_reset_provider_id)
        .bind(policy.sync_play_access.json_value())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        for (kind, value) in policy_permissions(policy) {
            set_permission_tx(&mut tx, &id, kind, value).await?;
        }

        crate::access_schedule_repository::replace_tx(&mut tx, &id, &policy.access_schedules)
            .await?;

        // `policy.BlockUnratedItems ?? Array.Empty<UnratedItem>()` and the six
        // list preferences; each stored as the delimited value list C# writes.
        let unrated: Vec<String> = policy
            .block_unrated_items
            .iter()
            .map(|u| u.json_name().into_owned())
            .collect();
        let guids = |ids: &[Uuid]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
        for (kind, values) in [
            (PreferenceKind::BlockUnratedItems, unrated),
            (PreferenceKind::BlockedTags, policy.blocked_tags.clone()),
            (PreferenceKind::AllowedTags, policy.allowed_tags.clone()),
            (
                PreferenceKind::EnabledChannels,
                guids(&policy.enabled_channels),
            ),
            (
                PreferenceKind::EnabledDevices,
                policy.enabled_devices.clone(),
            ),
            (
                PreferenceKind::EnabledFolders,
                guids(&policy.enabled_folders),
            ),
            (
                PreferenceKind::EnableContentDeletionFromFolders,
                policy.enable_content_deletion_from_folders.clone(),
            ),
        ] {
            set_preference_tx(&mut tx, &id, kind, &values).await?;
        }
        // One `SaveChangesAsync`: all or nothing.
        tx.commit().await.map_err(db_err)?;
        self.users_changed();
        drop(login_guard);
        self.announce_user_updated(user_id).await;
        Ok(PolicySaved {
            newly_disabled: policy.is_disabled && !was_disabled,
        })
    }

    /// The next legacy `InternalId` (C# `max(InternalId) + 1`), from any
    /// executor. Read inside the insert's transaction so two concurrent
    /// creations cannot mint the same id.
    async fn next_internal_id_on<'e, E>(executor: E) -> Result<i64, ServiceError>
    where
        E: sql::Executor<'e>,
    {
        let max: Option<i64> = sql::query_scalar(r#"SELECT MAX("InternalId") FROM "Users""#)
            .fetch_one(executor)
            .await
            .map_err(db_err)?;
        Ok(max.unwrap_or(0) + 1)
    }

    /// Inserts a fully-formed user row plus its default permissions/preferences,
    /// each of `granted` set true, inside one transaction (C#
    /// `CreateUserInternalAsync` + `Add`), returning the persisted row.
    /// `configure` runs against the open transaction so the caller can set the
    /// user up atomically.
    ///
    /// The duplicate-name guard and the `InternalId` high-water read live in
    /// that same transaction. Run outside it they were a check-then-act against
    /// the UNIQUE `IX_Users_Username`: concurrent creates of one name all saw
    /// "absent", all inserted, and every loser turned the contract's `400` into
    /// a `500` (measured live: 15 of 16 concurrent requests).
    async fn insert_user<F>(
        &self,
        name: &str,
        granted: &[PermissionKind],
        configure: F,
    ) -> Result<UserEntity, ServiceError>
    where
        F: for<'t> FnOnce(
            &'t mut sql::Tx<'_>,
            &'t str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), ServiceError>> + Send + 't>,
        >,
    {
        let id = Uuid::new_v4();
        let id_str = guid_to_db(id);

        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        if Self::user_id_by_name_on(&mut *tx, name, None)
            .await?
            .is_some()
        {
            return Err(ServiceError::invalid_input(format!(
                "A user with the name '{name}' already exists."
            )));
        }
        let internal_id = Self::next_internal_id_on(&mut *tx).await?;
        sql::query(
            r#"INSERT INTO "Users"
               ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
                "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
                "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess",
                "HidePlayedInLatest", "InternalId", "InvalidLoginAttemptCount",
                "MaxActiveSessions", "MustUpdatePassword",
                "PasswordResetProviderId", "PlayDefaultAudioTrack",
                "RememberAudioSelections", "RememberSubtitleSelections",
                "RowVersion", "SubtitleMode", "SyncPlayAccess", "Username", "NormalizedUsername")
               VALUES (?1, ?2, 0, 0, 0, 0, 1, 1, 1, ?3, 0, 0, 0, ?4, 1, 1, 1, 0, 0, 0, ?5, ?6)"#,
        )
        .bind(&id_str)
        .bind(DEFAULT_AUTH_PROVIDER_ID)
        .bind(internal_id)
        .bind(DEFAULT_PASSWORD_RESET_PROVIDER_ID)
        .bind(name)
        // 12.0 `User` constructor: `NormalizedUsername = Username.ToUpperInvariant()`.
        .bind(upper_invariant(name))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        seed_defaults(&mut tx, &id_str, granted).await?;
        configure(&mut tx, &id_str).await?;
        tx.commit().await.map_err(db_err)?;
        // A read for this id before it existed may have cached empty policy rows.
        self.db.invalidate_user_policy(&id_str);

        let user = self.require_user(id).await?;
        self.announce_account(USER_CREATED, &user).await;
        Ok(user)
    }
}

/// The C# `ValidUsernameRegex` (`^(?!\s)[\w\ \-'._@+]+(?<!\s)$`,
/// `UserManager.cs:119`) without its lookarounds, which [`valid_username`]
/// checks itself. .NET's `\w` is `[\p{L}\p{Mn}\p{Nd}\p{Pc}]`, narrower than
/// Rust's: it has no other numerics (`²`, `½`, `Ⅻ`) and no spacing marks.
static VALID_USERNAME: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[\p{L}\p{Mn}\p{Nd}\p{Pc} \-'._@+]+$")
        .expect("ValidUsernameRegex pattern is valid")
});

/// Validates a username against the C# `ValidUsernameRegex` plus the
/// `.`/`..` exclusions (`ThrowIfInvalidUsername`, `UserManager.cs:965`): word
/// characters, space and any of `- ' . _ @ +`, not starting or ending with a
/// space. One divergence: .NET's `$` also matches before a final newline, so
/// upstream admits `"alice\n"`; Ferrofin does not.
fn valid_username(name: &str) -> bool {
    VALID_USERNAME.is_match(name)
        && !name.starts_with(' ')
        && !name.ends_with(' ')
        && name != "."
        && name != ".."
}

/// Validates a username or returns [`ServiceError::InvalidInput`] (C#
/// `ThrowIfInvalidUsername`).
fn require_valid_username(name: &str) -> Result<(), ServiceError> {
    if valid_username(name) {
        Ok(())
    } else {
        Err(ServiceError::invalid_input(
            "Usernames can contain unicode symbols, numbers (0-9), dashes (-), \
             underscores (_), apostrophes ('), and periods (.)",
        ))
    }
}

impl ferrofin_traits::security::AuthProviderRegistry for FerrofinUserManager {
    fn set_extension_providers(&self, providers: Vec<Arc<dyn AuthenticationManager>>) {
        FerrofinUserManager::set_extension_providers(self, providers);
    }
    fn set_extension_reset_providers(&self, providers: Vec<Arc<dyn PasswordResetManager>>) {
        FerrofinUserManager::set_extension_reset_providers(self, providers);
    }
}

#[async_trait]
impl UserManager for FerrofinUserManager {
    async fn get_users(&self) -> Result<Vec<UserEntity>, ServiceError> {
        sql::query_as::<UserEntity>(r#"SELECT * FROM "Users" ORDER BY "Username""#)
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)
    }

    async fn initialize(&self) -> Result<(), ServiceError> {
        if self.user_count().await? > 0 {
            return Ok(());
        }

        // C# uses the host user name; here it is not readily available, so fall
        // back to the same default Jellyfin uses when the host name is unusable.
        let default_name = std::env::var("USER")
            .ok()
            .filter(|n| valid_username(n))
            .unwrap_or_else(|| DEFAULT_BOOTSTRAP_USERNAME.to_owned());

        self.create_first_admin(&default_name).await.map(drop)
    }

    async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
        self.fetch_user(id).await
    }

    async fn get_first_user(&self) -> Result<Option<UserEntity>, ServiceError> {
        sql::query_as::<UserEntity>(r#"SELECT * FROM "Users" ORDER BY "InternalId" LIMIT 1"#)
            .fetch_optional(self.db.pool())
            .await
            .map_err(db_err)
    }

    async fn get_user_by_name(&self, name: &str) -> Result<Option<UserEntity>, ServiceError> {
        // 12.0 `UserManager.GetUserByName` (:163): an exact match on
        // `NormalizedUsername` against `name.ToUpperInvariant()` — which is
        // also how `AuthenticateUser` re-finds the user (:588, :594).
        sql::query_as::<UserEntity>(
            r#"SELECT * FROM "Users" WHERE "NormalizedUsername" = ?1 LIMIT 1"#,
        )
        .bind(upper_invariant(name))
        .fetch_optional(self.db.pool())
        .await
        .map_err(db_err)
    }

    async fn rename_user(
        &self,
        user_id: Uuid,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), ServiceError> {
        require_valid_username(new_name)?;
        if old_name == new_name {
            return Err(ServiceError::invalid_input(
                "The new and old names must be different.",
            ));
        }

        // Clash guard, existence check and the UPDATE in ONE writer
        // transaction: `IX_Users_Username` is UNIQUE, so a guard read from the
        // read pool loses the same way `create_user`'s did — the rename that
        // gets there second fails the index and turns a `400` into a `500`.
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        if Self::user_id_by_name_on(&mut *tx, new_name, Some(guid_to_db(user_id)))
            .await?
            .is_some()
        {
            return Err(ServiceError::invalid_input(format!(
                "A user with the name '{new_name}' already exists."
            )));
        }

        // Ensure the user exists before updating (C# throws ResourceNotFound).
        if Self::fetch_user_on(&mut *tx, user_id).await?.is_none() {
            return Err(ServiceError::not_found(format!("user {user_id}")));
        }
        sql::query(
            // `UpdateUserInternalAsync` marks the user `Modified`, so EF bumps `RowVersion`.
            r#"UPDATE "Users" SET "Username" = ?2, "NormalizedUsername" = ?3,
                "RowVersion" = "RowVersion" + 1
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(user_id))
        .bind(new_name)
        // 12.0 `RenameUser` (:201-202): `NormalizedUsername = Username.ToUpperInvariant()`.
        .bind(upper_invariant(new_name))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // Divergence from upstream, which leaves the file: the profile image
        // directory is keyed by username, so it follows the rename. Otherwise a
        // new user taking the old name would overwrite this user's avatar.
        let moved = self
            .move_profile_image_on(&mut tx, user_id, old_name, new_name)
            .await?;
        if let Err(e) = tx.commit().await {
            if let Some((from, to)) = moved
                && let Err(undo) = tokio::fs::rename(&to, &from).await
            {
                tracing::warn!(user_id = %user_id, error = %undo, "restoring profile image after failed rename");
            }
            return Err(db_err(e));
        }
        self.users_changed();
        self.announce_user_updated(user_id).await;
        Ok(())
    }

    async fn update_user(&self, user: &UserEntity) -> Result<(), ServiceError> {
        // Ensure the row exists (C# ResourceNotFound). The sibling
        // permission/preference/schedule collections are managed through their
        // own helpers; this persists the flat `Users` columns. Session activity
        // stamps `LastActivityDate` on its own (`record_user_activity`), so a
        // save from an entity read before that stamp never moves it back, nor
        // clears it.
        let id = Uuid::parse_str(&user.id)
            .map_err(|_| ServiceError::invalid_input("user id is not a valid guid"))?;

        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let stored = Self::fetch_user_on(&mut *tx, id)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("user {id}")))?;
        // `SetValues` marks the user `Modified`, and EF bumps `RowVersion`, only
        // when a value differs: the startup wizard saves the unchanged user.
        let saved = UserEntity {
            last_activity_date: if user.last_activity_date.is_none()
                || stored.last_activity_date > user.last_activity_date
            {
                stored.last_activity_date
            } else {
                user.last_activity_date
            },
            normalized_username: upper_invariant(&user.username),
            row_version: stored.row_version,
            ..user.clone()
        };
        let bump = i64::from(saved != stored);
        if Self::user_id_by_name_on(&mut *tx, &user.username, Some(user.id.clone()))
            .await?
            .is_some()
        {
            return Err(ServiceError::invalid_input(format!(
                "A user with the name '{}' already exists.",
                user.username
            )));
        }
        sql::query(
            r#"UPDATE "Users" SET
                "AudioLanguagePreference" = ?2, "AuthenticationProviderId" = ?3,
                "CastReceiverId" = ?4, "DisplayCollectionsView" = ?5,
                "DisplayMissingEpisodes" = ?6, "EnableAutoLogin" = ?7,
                "EnableLocalPassword" = ?8, "EnableNextEpisodeAutoPlay" = ?9,
                "EnableUserPreferenceAccess" = ?10, "HidePlayedInLatest" = ?11,
                "InternalId" = ?12, "InvalidLoginAttemptCount" = ?13,
                "LastActivityDate" = CASE
                    WHEN ?14 IS NULL OR "LastActivityDate" > ?14 THEN "LastActivityDate"
                    ELSE ?14 END,
                "LastLoginDate" = ?15,
                "LoginAttemptsBeforeLockout" = ?16, "MaxActiveSessions" = ?17,
                "MaxParentalRatingScore" = ?18, "MaxParentalRatingSubScore" = ?19,
                "MustUpdatePassword" = ?20,
                "Password" = ?21, "PasswordResetProviderId" = ?22,
                "PlayDefaultAudioTrack" = ?23, "RememberAudioSelections" = ?24,
                "RememberSubtitleSelections" = ?25, "RemoteClientBitrateLimit" = ?26,
                "SubtitleLanguagePreference" = ?27, "SubtitleMode" = ?28,
                "SyncPlayAccess" = ?29, "Username" = ?30, "NormalizedUsername" = ?31,
                "RowVersion" = "RowVersion" + ?32
               WHERE "Id" = ?1"#,
        )
        .bind(&user.id)
        .bind(&user.audio_language_preference)
        .bind(&user.authentication_provider_id)
        .bind(&user.cast_receiver_id)
        .bind(user.display_collections_view)
        .bind(user.display_missing_episodes)
        .bind(user.enable_auto_login)
        .bind(user.enable_local_password)
        .bind(user.enable_next_episode_auto_play)
        .bind(user.enable_user_preference_access)
        .bind(user.hide_played_in_latest)
        .bind(user.internal_id)
        .bind(user.invalid_login_attempt_count)
        .bind(opt_datetime_to_db(user.last_activity_date))
        .bind(opt_datetime_to_db(user.last_login_date))
        .bind(user.login_attempts_before_lockout)
        .bind(user.max_active_sessions)
        .bind(user.max_parental_rating_score)
        .bind(user.max_parental_rating_sub_score)
        .bind(user.must_update_password)
        .bind(&user.password)
        .bind(&user.password_reset_provider_id)
        .bind(user.play_default_audio_track)
        .bind(user.remember_audio_selections)
        .bind(user.remember_subtitle_selections)
        .bind(user.remote_client_bitrate_limit)
        .bind(&user.subtitle_language_preference)
        .bind(user.subtitle_mode)
        .bind(user.sync_play_access)
        .bind(&saved.username)
        .bind(&saved.normalized_username)
        .bind(bump)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.users_changed();
        Ok(())
    }

    async fn record_user_activity(
        &self,
        user: &UserEntity,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ServiceError> {
        crate::user_activity_repository::stamp_last_activity(&self.db, &user.id, at).await
    }

    async fn create_user(&self, name: &str) -> Result<UserEntity, ServiceError> {
        require_valid_username(name)?;
        // The "name already taken" guard lives inside `insert_user`'s
        // transaction — see its docs for why it cannot live out here.
        self.insert_user(name, &[], |_tx, _uid| Box::pin(async { Ok(()) }))
            .await
    }

    async fn create_first_admin(&self, name: &str) -> Result<UserEntity, ServiceError> {
        require_valid_username(name)?;
        // Granted on the entity before its `Add`, so inserted at `RowVersion` 0.
        self.insert_user(name, BOOTSTRAP_PERMISSIONS, |_tx, _uid| {
            Box::pin(async { Ok(()) })
        })
        .await
    }

    async fn create_external_user(
        &self,
        name: &str,
        setup: &ExternalUserSetup,
    ) -> Result<UserEntity, ServiceError> {
        require_valid_username(name)?;
        // Hashed before the transaction opens, so PBKDF2 never holds the
        // writer; the secret itself is dropped here.
        let password = if setup.unusable_password {
            self.default_provider
                .format_password_hash(&ferrofin_common::cryptography::unusable_password())
                .await?
        } else {
            None
        };
        // Set up inside the insert's transaction: committed first and set up
        // after, the row would for a moment be a passwordless local account,
        // which the built-in provider signs in with an empty password.
        let setup = setup.clone();
        let user = self
            .insert_user(name, &[], move |tx, id| {
                Box::pin(async move {
                    if let Some(hash) = password.as_deref() {
                        user_repository::set_password(&mut **tx, id, Some(hash))
                            .await
                            .map_err(db_err)?;
                    }
                    user_repository::set_providers(
                        &mut **tx,
                        id,
                        &setup.authentication_provider_id,
                        &setup.password_reset_provider_id,
                    )
                    .await
                    .map_err(db_err)?;
                    set_permission_tx(
                        tx,
                        id,
                        PermissionKind::EnableAllFolders,
                        setup.enable_all_folders,
                    )
                    .await?;
                    if let Some(folders) = &setup.enabled_folders {
                        set_preference_tx(tx, id, PreferenceKind::EnabledFolders, folders).await?;
                    }
                    Ok(())
                })
            })
            .await?;
        // `CreateUserAsync` publishes `UserCreatedEventArgs`, which
        // `UserCreatedLogger` records, whoever created the user.
        if let Some(activity) = &self.activity
            && let Err(error) = activity
                .create_entry(ferrofin_traits::activity::ActivityLogCreate {
                    name: self
                        .localization
                        .format_server_localized("UserCreatedWithName", &[&user.username]),
                    type_: "UserCreated".to_owned(),
                    user_id: Uuid::parse_str(&user.id).ok(),
                    ..Default::default()
                })
                .await
        {
            tracing::debug!(user_id = %user.id, error = %error, "could not record the user's creation");
        }
        Ok(user)
    }

    async fn delete_user(&self, user_id: Uuid) -> Result<(), ServiceError> {
        // "At least one user" and "at least one admin" are invariants over the
        // whole table, so they are read INSIDE the transaction that deletes —
        // SQLite has a single writer connection, which makes that read
        // unovertakeable. Read from the pool instead, they were a check-then-act:
        // two concurrent deletes of the last two accounts both read "2 users, 2
        // admins", both passed, and the table went 2 -> 0 (measured live — every
        // account and its data gone, with no admin left to recover through).
        // The row deletions are in the same transaction, so a failure part-way
        // no longer strands a user's permissions/preferences either.
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let user = Self::fetch_user_on(&mut *tx, user_id)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("user {user_id}")))?;

        if Self::user_count_on(&mut *tx).await? == 1 {
            return Err(ServiceError::invalid_input(format!(
                "The user '{}' cannot be deleted because there must be at least one user \
                 in the system.",
                user.username
            )));
        }

        if has_permission(&mut *tx, &user.id, PermissionKind::IsAdministrator).await?
            && Self::admin_count_on(&mut *tx).await? == 1
        {
            return Err(ServiceError::invalid_input(format!(
                "The user '{}' cannot be deleted because there must be at least one admin \
                 user in the system.",
                user.username
            )));
        }

        // The `Permissions`/`Preferences`/`AccessSchedules`/`ImageInfos` rows and
        // the user's `FerrofinExternalIdentities` links are removed with the
        // user; delete them explicitly so the port does not depend on schema
        // cascade configuration.
        for table in [
            "Permissions",
            "Preferences",
            "AccessSchedules",
            "ImageInfos",
            "FerrofinExternalIdentities",
        ] {
            let sql = format!(r#"DELETE FROM "{table}" WHERE "UserId" = ?1"#);
            sql::query(sql::AssertSqlSafe(sql))
                .bind(guid_to_db(user_id))
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
        sql::query(r#"DELETE FROM "Users" WHERE "Id" = ?1"#)
            .bind(guid_to_db(user_id))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.users_changed();
        self.announce_account(USER_DELETED, &user).await;
        Ok(())
    }

    async fn reset_password(&self, user_id: Uuid) -> Result<(), ServiceError> {
        // C# `ResetPassword` == `ChangePassword(userId, string.Empty)`.
        self.change_password(user_id, "").await
    }

    async fn change_password(&self, user_id: Uuid, new_password: &str) -> Result<(), ServiceError> {
        let login_lock = self.login_lock(&guid_to_db(user_id));
        let login_guard = login_lock.lock().await;
        let user = self.require_user(user_id).await?;

        if new_password.trim().is_empty()
            && has_permission(self.db.pool(), &user.id, PermissionKind::IsAdministrator).await?
        {
            return Err(ServiceError::invalid_input(
                "Admin user passwords must not be empty",
            ));
        }

        let candidates = self.authentication_providers_for(Some(&user)).await?;
        let provider = candidates[0]; // The invalid-provider fallback guarantees a candidate.
        provider.change_password(&user, new_password).await?;
        // The built-in provider supplies the hash while this manager owns its
        // database write. External providers own their credential store.
        if provider.id() == DEFAULT_AUTH_PROVIDER_ID {
            let hash = self
                .default_provider
                .format_password_hash(new_password)
                .await?;
            user_repository::set_password(self.db.writer(), &guid_to_db(user_id), hash.as_deref())
                .await
                .map_err(db_err)?;
        }
        self.users_changed();
        // C# publishes `UserPasswordChangedEventArgs` once the user lock is
        // released, whichever provider saved the password.
        drop(login_guard);
        self.log_password_changed(user_id, &user.username).await;
        self.announce_account(USER_PASSWORD_CHANGED, &user).await;
        Ok(())
    }

    async fn authenticate_user(
        &self,
        username: &str,
        password: &str,
        remote_endpoint: &str,
        is_user_session: bool,
    ) -> Result<Option<UserEntity>, ServiceError> {
        if username.trim().is_empty() {
            return Err(ServiceError::invalid_input("username must not be empty"));
        }

        let user = self.get_user_by_name(username).await?;
        // Ferrofin's login backoff paces repeated failures before the lock, so
        // a waiting attempt holds nothing. The attempt is dropped on every way
        // out but success, which counts as a failure.
        let Some((wait, attempt)) = self.admit_login(user.as_ref(), username, remote_endpoint)
        else {
            // Answered as a wrong password, which every caller already handles.
            return Ok(None);
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        // Authentication reads the user before password verification and writes
        // its counters afterwards. A writer transaction alone cannot serialize
        // that whole span. Match C#'s per-user lock and reload inside it.
        let login_lock = self.login_lock(user.as_ref().map_or("", |user| user.id.as_str()));
        let _login_guard = login_lock.lock().await;
        let user = self.get_user_by_name(username).await?;

        let (user, success) = self
            .authenticate_with_providers(username, password, user)
            .await?;

        let Some(mut user) = user else {
            // No such user: an auth failure regardless of provider result. Security
            // audit trail — never log the attempted password.
            tracing::warn!(username, reason = "unknown_user", "login failed");
            return Err(ServiceError::unauthorized(INVALID_CREDENTIALS_MESSAGE));
        };

        self.ensure_sign_in_allowed(&user, remote_endpoint).await?;

        if !success {
            self.record_login_failure(&user).await?;
            return Ok(None);
        }

        // Upstream's default provider migrates a legacy hash once the password
        // verified ("Migrate old hashes to the new default"); the entity it
        // changed is saved with the successful login.
        if user
            .authentication_provider_id
            .eq_ignore_ascii_case(DEFAULT_AUTH_PROVIDER_ID)
            && let Some(stored) = user.password.as_deref()
            && let Some(hash) = self
                .default_provider
                .upgraded_hash(stored, password)
                .await?
        {
            user_repository::set_password(self.db.writer(), &user.id, Some(&hash))
                .await
                .map_err(db_err)?;
            tracing::info!(user_id = %user.id, "migrated password hash to the current default");
            user.password = Some(hash);
        }

        // Success: reset the failure counter and, for a real user session, stamp
        // the login/activity dates.
        let now = chrono::Utc::now();
        if is_user_session {
            sql::query(
                r#"UPDATE "Users" SET "InvalidLoginAttemptCount" = 0,
                    "LastActivityDate" = ?2, "LastLoginDate" = ?2 WHERE "Id" = ?1"#,
            )
            .bind(&user.id)
            .bind(datetime_to_db(now))
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
            user.invalid_login_attempt_count = 0;
            user.last_activity_date = Some(now);
            user.last_login_date = Some(now);
        } else {
            sql::query(r#"UPDATE "Users" SET "InvalidLoginAttemptCount" = 0 WHERE "Id" = ?1"#)
                .bind(&user.id)
                .execute(self.db.writer())
                .await
                .map_err(db_err)?;
            user.invalid_login_attempt_count = 0;
        }

        tracing::info!(user_id = %user.id, username = %user.username, "login succeeded");
        attempt.succeeded();
        // The writes above touch this user's row only.
        self.user_changed(&user.id);
        Ok(Some(user))
    }

    async fn ensure_sign_in_allowed(
        &self,
        user: &UserEntity,
        remote_endpoint: &str,
    ) -> Result<(), ServiceError> {
        // The account's name: a sign-in without a password has no typed one.
        let username = user.username.as_str();
        if has_permission(self.db.pool(), &user.id, PermissionKind::IsDisabled).await? {
            tracing::warn!(username, user_id = %user.id, reason = "disabled", "login failed");
            return Err(ServiceError::Forbidden(format!(
                "The {username} account is currently disabled. Please consult with your administrator."
            )));
        }

        if !self.is_local_client(remote_endpoint)
            && !has_permission(self.db.pool(), &user.id, PermissionKind::EnableRemoteAccess).await?
        {
            tracing::warn!(username, user_id = %user.id, reason = "remote_access", "login failed");
            return Err(ServiceError::Forbidden(
                "remote access is not permitted for this user".to_owned(),
            ));
        }

        if !is_parental_schedule_allowed(self.db.pool(), &user.id, chrono::Local::now()).await? {
            tracing::warn!(username, user_id = %user.id, reason = "parental_schedule", "login failed");
            return Err(ServiceError::Forbidden(
                "User is not allowed access at this time.".to_owned(),
            ));
        }
        Ok(())
    }

    async fn get_authentication_providers(&self) -> Result<Vec<NameIdPair>, ServiceError> {
        let mut pairs = Vec::new();
        for provider in self.registered_providers() {
            if provider.is_enabled().await? {
                pairs.push(NameIdPair {
                    name: Some(provider.name().to_owned()),
                    id: Some(provider.id().to_owned()),
                });
            }
        }
        // C# `OrderBy(i => i is DefaultAuthenticationProvider ? 0 : 1)
        // .ThenBy(i => i.Name)`: a stable sort, the names compared in the
        // current culture (`Comparer<string>.Default`). A stock server lists
        // Default alone, which needs no comparer.
        if pairs.len() < 2 {
            return Ok(pairs);
        }
        let comparer =
            ferrofin_util::current_culture::comparer(&ferrofin_util::current_culture::capture())
                .ok();
        pairs.sort_by(|a, b| {
            let rank =
                |p: &NameIdPair| i32::from(p.id.as_deref() != Some(DEFAULT_AUTH_PROVIDER_ID));
            let (a_name, b_name) = (
                a.name.as_deref().unwrap_or_default(),
                b.name.as_deref().unwrap_or_default(),
            );
            rank(a).cmp(&rank(b)).then_with(|| {
                comparer.as_ref().map_or_else(
                    || a_name.cmp(b_name),
                    |comparer| comparer.compare(a_name, b_name),
                )
            })
        });
        Ok(pairs)
    }

    async fn get_password_reset_providers(&self) -> Result<Vec<NameIdPair>, ServiceError> {
        // C# `Where(IsEnabled).OrderBy(i => i is DefaultPasswordResetProvider
        // ? 0 : 1).ThenBy(i => i.Name)`: the built-in provider is always
        // enabled and first, the rest follow by name in the current culture.
        let mut pairs = Vec::new();
        for provider in self.extension_reset_providers() {
            if provider.is_enabled().await? {
                pairs.push(NameIdPair {
                    name: Some(provider.name().to_owned()),
                    id: Some(provider.id().to_owned()),
                });
            }
        }
        if pairs.len() > 1 {
            let comparer = ferrofin_util::current_culture::comparer(
                &ferrofin_util::current_culture::capture(),
            )
            .ok();
            pairs.sort_by(|a, b| {
                let (a, b) = (
                    a.name.as_deref().unwrap_or_default(),
                    b.name.as_deref().unwrap_or_default(),
                );
                comparer
                    .as_ref()
                    .map_or_else(|| a.cmp(b), |comparer| comparer.compare(a, b))
            });
        }
        pairs.insert(
            0,
            NameIdPair {
                name: Some(DEFAULT_PASSWORD_RESET_PROVIDER_NAME.to_owned()),
                id: Some(DEFAULT_PASSWORD_RESET_PROVIDER_ID.to_owned()),
            },
        );
        Ok(pairs)
    }

    async fn start_forgot_password_process(
        &self,
        entered_username: &str,
        is_in_network: bool,
    ) -> Result<ForgotPasswordResult, ServiceError> {
        let user = if entered_username.trim().is_empty() {
            None
        } else {
            self.get_user_by_name(entered_username).await?
        };
        let default = DefaultPasswordResetProvider::new(self);
        // Upstream then saves the user unchanged (`UpdateUserAsync`) for a
        // local request; a provider here gets the row read-only, so there is
        // nothing of its to save.
        self.password_reset_provider_for(user.as_ref(), &default)
            .await?
            .start_forgot_password_process(user.as_ref(), entered_username, is_in_network)
            .await
    }

    async fn redeem_password_reset_pin(&self, pin: &str) -> Result<PinRedeemResult, ServiceError> {
        let default = DefaultPasswordResetProvider::new(self);
        // Every provider, enabled or not, in upstream's order: the built-in
        // one first. The built-in one serializes its own file work.
        let providers: Vec<&dyn PasswordResetManager> =
            std::iter::once(&default as &dyn PasswordResetManager)
                .chain(self.extension_reset_providers())
                .collect();
        Self::redeem_with(&providers, pin).await
    }

    async fn get_user_dto(
        &self,
        user: &UserEntity,
        server_id: Option<String>,
    ) -> Result<UserDto, ServiceError> {
        let id = &user.id;
        let pool = self.db.pool();

        // Read-through DTO cache (the other half of Jellyfin's in-memory
        // UserManager): a hit skips both round-trips below. Validated against
        // `user` itself and cleared on every mutation — see `auth_cache`.
        if let Some(mut dto) = self.auth_cache.get_user_dto(user) {
            if server_id.is_some() {
                dto.server_id = server_id;
            }
            return Ok(dto);
        }

        // `UserDto.Id` is C# `User.Id`, a `Guid` that is never empty. Degrading a
        // malformed stored id to the nil GUID would hand the client a `UserDto`
        // it cannot act on — every later `/Users/{id}/…` call 404s — while the
        // response still looks successful. Fail loudly instead. (Read after the
        // cache probe so a hit stays free.)
        let user_uuid = Uuid::parse_str(id)
            .map_err(|_| ServiceError::Backend("stored user id is not a guid".to_owned()))?;

        // Captured before the perms/prefs reads below, so a policy change that
        // lands while this DTO is being assembled cancels the write rather than
        // parking the pre-change policy in the cache for a TTL.
        let generation = self.auth_cache.generation();

        // Bulk-load this user's permissions and preferences up front — ONE
        // round-trip — instead of the ~40 per-kind lookups the policy/config
        // build otherwise fans out (an N+1 that convoyed the pool under
        // concurrent load; the pair of loads was then fused, this is a
        // per-request hot path via /Users/Me and authenticate).
        let (perms, prefs) = load_permission_and_preference_maps(pool, id).await?;

        // Config-only list-valued preferences → the DTO's Guid collections.
        let ordered_views = guid_pref(&prefs, PreferenceKind::OrderedViews);
        let grouped_folders = guid_pref(&prefs, PreferenceKind::GroupedFolders);
        let my_media_excludes = guid_pref(&prefs, PreferenceKind::MyMediaExcludes);
        let latest_items_excludes = guid_pref(&prefs, PreferenceKind::LatestItemExcludes);

        let configuration = UserConfiguration {
            subtitle_mode: subtitle_mode_from_i32(user.subtitle_mode),
            hide_played_in_latest: user.hide_played_in_latest,
            enable_local_password: user.enable_local_password,
            play_default_audio_track: user.play_default_audio_track,
            display_collections_view: user.display_collections_view,
            display_missing_episodes: user.display_missing_episodes,
            audio_language_preference: user.audio_language_preference.clone(),
            remember_audio_selections: user.remember_audio_selections,
            enable_next_episode_auto_play: user.enable_next_episode_auto_play,
            remember_subtitle_selections: user.remember_subtitle_selections,
            subtitle_language_preference: Some(
                user.subtitle_language_preference
                    .clone()
                    .unwrap_or_default(),
            ),
            ordered_views,
            grouped_folders,
            my_media_excludes,
            latest_items_excludes,
            cast_receiver_id: self
                .resolve_cast_receiver_id(user.cast_receiver_id.clone())
                .await,
        };

        let policy = build_user_policy(pool, user, user_uuid, &perms, &prefs).await?;

        // `GetImageCacheTag(User)`: the profile image's OWN path with its
        // `LastModified`, the one tag upstream does not take from an item.
        let primary_image_tag = if let Some(processor) = &self.image_processor
            && let Some(image) = self.get_profile_image(user_uuid).await?
        {
            processor
                .get_image_cache_tag_for_path(&image.path, image.date_modified)
                .await?
        } else {
            None
        };
        let mut dto = UserDto {
            name: Some(user.username.clone()),
            id: user_uuid,
            primary_image_tag,
            // The manager's own id (set by the composition root) so
            // `UserDto.ServerId` is never null; a caller-supplied id is applied
            // after caching so the cached copy stays caller-independent.
            server_id: self.server_id.clone(),
            enable_auto_login: Some(user.enable_auto_login),
            last_login_date: user.last_login_date,
            last_activity_date: user.last_activity_date,
            // `HasPassword`/`HasConfiguredPassword` keep their defaults: Jellyfin
            // 12 stopped reporting whether a user has a password (PR 14950), as
            // it told anyone, the anonymous `/Users/Public` caller included,
            // which accounts have none.
            configuration: Some(configuration),
            policy: Some(policy),
            ..UserDto::default()
        };
        self.auth_cache.put_user_dto(generation, user, dto.clone());
        if server_id.is_some() {
            dto.server_id = server_id;
        }
        Ok(dto)
    }

    async fn user_primary_image_tag(
        &self,
        user: &UserEntity,
    ) -> Result<Option<String>, ServiceError> {
        // A hit copies the one tag instead of the whole DTO; a miss builds the
        // DTO (and caches it) exactly as `get_user_dto` would.
        if let Some(tag) = self.auth_cache.primary_image_tag(user) {
            return Ok(tag);
        }
        Ok(self.get_user_dto(user, None).await?.primary_image_tag)
    }

    async fn latest_items_excludes(&self, user: &UserEntity) -> Result<Vec<Uuid>, ServiceError> {
        // A hit copies the one list instead of the whole DTO; a miss builds the
        // DTO (and caches it) exactly as `get_user_dto` would.
        if let Some(excludes) = self.auth_cache.latest_items_excludes(user) {
            return Ok(excludes);
        }
        Ok(self
            .get_user_dto(user, None)
            .await?
            .configuration
            .map_or_default(|c| c.latest_items_excludes))
    }

    async fn update_configuration(
        &self,
        user_id: Uuid,
        config: &UserConfiguration,
    ) -> Result<(), ServiceError> {
        self.require_user(user_id).await?;
        let id = guid_to_db(user_id);
        let cast_receiver_id = self
            .accepted_cast_receiver_id(config.cast_receiver_id.as_deref())
            .await;

        // One writer transaction, as upstream's single `SaveChangesAsync`.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        sql::query(
            r#"UPDATE "Users" SET
                "AudioLanguagePreference" = ?2, "PlayDefaultAudioTrack" = ?3,
                "SubtitleLanguagePreference" = ?4, "DisplayMissingEpisodes" = ?5,
                "SubtitleMode" = ?6, "DisplayCollectionsView" = ?7,
                "EnableLocalPassword" = ?8, "HidePlayedInLatest" = ?9,
                "RememberAudioSelections" = ?10, "RememberSubtitleSelections" = ?11,
                "EnableNextEpisodeAutoPlay" = ?12,
                "CastReceiverId" = coalesce(?13, "CastReceiverId"),
                "RowVersion" = "RowVersion" + 1
               WHERE "Id" = ?1"#,
        )
        .bind(&id)
        .bind(&config.audio_language_preference)
        .bind(config.play_default_audio_track)
        .bind(&config.subtitle_language_preference)
        .bind(config.display_missing_episodes)
        .bind(config.subtitle_mode.json_value())
        .bind(config.display_collections_view)
        .bind(config.enable_local_password)
        .bind(config.hide_played_in_latest)
        .bind(config.remember_audio_selections)
        .bind(config.remember_subtitle_selections)
        .bind(config.enable_next_episode_auto_play)
        .bind(cast_receiver_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        // The list-valued configuration fields are stored as user preferences,
        // as the hyphenated strings C# persists.
        for (kind, values) in [
            (PreferenceKind::OrderedViews, &config.ordered_views),
            (PreferenceKind::GroupedFolders, &config.grouped_folders),
            (PreferenceKind::MyMediaExcludes, &config.my_media_excludes),
            (
                PreferenceKind::LatestItemExcludes,
                &config.latest_items_excludes,
            ),
        ] {
            let strings: Vec<String> = values.iter().map(Uuid::to_string).collect();
            set_preference_tx(&mut tx, &id, kind, &strings).await?;
        }
        tx.commit().await.map_err(db_err)?;
        self.users_changed();
        Ok(())
    }

    async fn update_policy(&self, user_id: Uuid, policy: &UserPolicy) -> Result<(), ServiceError> {
        self.save_policy(user_id, policy, false).await.map(|_| ())
    }

    async fn update_policy_guarded(
        &self,
        user_id: Uuid,
        policy: &UserPolicy,
    ) -> Result<PolicySaved, ServiceError> {
        self.save_policy(user_id, policy, true).await
    }

    /// One writer transaction reads the flag, counts the administrators and
    /// writes, so concurrent sign-ins cannot both demote one of the last two
    /// administrators. It takes no login lock: the password path calls it
    /// while holding the user's, which does not nest (`save_policy` would wait
    /// on it forever).
    ///
    /// It announces nothing, unlike a policy save: upstream's LDAP plugin
    /// writes the flag with `UpdateUserAsync` (jellyfin-plugin-ldapauth v24,
    /// `LdapAuthenticationProviderPlugin.Authenticate`), which publishes no
    /// `UserUpdatedEventArgs`.
    async fn apply_external_administrator(
        &self,
        user_id: Uuid,
        administrator: bool,
    ) -> Result<AdminFlagOutcome, ServiceError> {
        let id = guid_to_db(user_id);
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let user = Self::fetch_user_on(&mut *tx, user_id)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("user {user_id}")))?;
        if has_permission(&mut *tx, &id, PermissionKind::IsAdministrator).await? == administrator {
            return Ok(AdminFlagOutcome::Unchanged);
        }
        if !administrator && Self::admin_count_on(&mut *tx).await? <= 1 {
            tracing::warn!(
                user_id = %user.id,
                username = %user.username,
                "sign-in would demote the last administrator; keeping them one"
            );
            return Ok(AdminFlagOutcome::KeptLastAdministrator);
        }
        set_permission_tx(&mut tx, &id, PermissionKind::IsAdministrator, administrator).await?;
        tx.commit().await.map_err(db_err)?;
        self.users_changed();
        tracing::info!(
            user_id = %user.id,
            username = %user.username,
            administrator,
            "sign-in set the administrator flag"
        );
        Ok(AdminFlagOutcome::Applied)
    }

    async fn save_profile_image(
        &self,
        user: &UserEntity,
        content: &[u8],
        _mime_type: &str,
        extension: &str,
    ) -> Result<(), ServiceError> {
        let Some(base) = &self.profile_image_dir else {
            return Err(ServiceError::backend(
                "save_profile_image requires a profile-image directory",
            ));
        };
        // Write `{base}/{Username}/profile{ext}` (extension carries its dot),
        // refusing a username that escapes `base` (C# `PathHelper.IsContainedIn`).
        let base = base.resolve();
        let dir = base.join(&user.username);
        if !ferrofin_util::path_helper::is_contained_in(
            &base.to_string_lossy(),
            &dir.to_string_lossy(),
        ) {
            return Err(ServiceError::invalid_input("Invalid user."));
        }
        let ext = extension.trim_start_matches('.');
        let dest = dir.join(format!("profile.{ext}"));
        std::fs::create_dir_all(&dir)
            .map_err(|e| ServiceError::backend(format!("create profile-image dir: {e}")))?;
        std::fs::write(&dest, content)
            .map_err(|e| ServiceError::backend(format!("write profile image: {e}")))?;
        // One image per user: replace any existing row (unique index on UserId).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        user_repository::replace_profile_image(&mut tx, &user.id, &dest.to_string_lossy())
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.users_changed();
        Ok(())
    }

    async fn clear_profile_image(&self, user: &UserEntity) -> Result<(), ServiceError> {
        // `DeleteUserImage`: delete the file, then the row. The row delete is held
        // open so a failure C# lets escape keeps it, as upstream does.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let path = user_repository::delete_profile_image(&mut *tx, &user.id)
            .await
            .map_err(db_err)?;
        if let Some(path) = path {
            match tokio::fs::remove_file(&path).await {
                // C# `File.Delete` ignores a missing file.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                // `UnauthorizedAccessException` escapes the controller's
                // `catch (IOException)`: the request fails and the row stays.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::IsADirectory
                    ) =>
                {
                    return Err(ServiceError::backend(format!("delete profile image: {e}")));
                }
                Err(e) => {
                    tracing::warn!(user_id = %user.id, path, error = %e, "deleting user profile image failed");
                }
                Ok(()) => {}
            }
        }
        tx.commit().await.map_err(db_err)?;
        self.users_changed();
        Ok(())
    }

    async fn get_profile_image(
        &self,
        user_id: Uuid,
    ) -> Result<Option<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
        let row = user_repository::profile_image(self.db.pool(), &guid_to_db(user_id))
            .await
            .map_err(db_err)?;
        Ok(row.map(|r| ferrofin_traits::options::ItemImageInfo {
            path: r.path,
            image_type: ferrofin_model::entities::ImageType::Profile,
            date_modified: r.last_modified,
            width: 0,
            height: 0,
            blur_hash: None,
        }))
    }
}

/// Assembles a user's [`UserPolicy`] from the `Users` row plus its
/// `Permissions`/`Preferences`/`AccessSchedules` (the policy half of C#
/// `GetUserDto`). Extracted from `get_user_dto` so that method stays small.
///
/// The length is inherent: [`UserPolicy`] is a wide, flat 1:1 projection of many
/// permission flags, and a single struct literal reads best (splitting it would
/// only scatter the mapping), so the line-count lint is allowed here.
#[allow(clippy::too_many_lines)]
/// Loads all of a user's permission AND preference rows in **one** round-trip,
/// keyed by `Kind` (permissions as bools, preferences as the raw stored string;
/// list values are delimiter-joined and split by [`pref`]).
///
/// Replaces the per-kind `has_permission` fan-out — and the former
/// two-queries-per-DTO pair — with a single `UNION ALL` over the two small
/// indexed `(UserId, Kind)` tables: the DTO-building path is a per-request hot
/// path (`/Users/Me`, authenticate), so round-trips matter more than rows.
/// The two casts give a permission's bool as "0"/"1" for the union's text column
/// on both backends: PostgreSQL's boolean cast straight to text is "false"/"true".
async fn load_permission_and_preference_maps(
    pool: &sql::Pool,
    user_id: &str,
) -> Result<(HashMap<i32, bool>, HashMap<i32, String>), ServiceError> {
    let rows: Vec<(i32, i32, String)> = sql::query_as(
        r#"SELECT 0 AS "Src", "Kind", CAST(CAST("Value" AS INTEGER) AS TEXT) AS "Value"
           FROM "Permissions" WHERE "UserId" = ?1
           UNION ALL
           SELECT 1, "Kind", "Value" FROM "Preferences" WHERE "UserId" = ?1"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let mut perms = HashMap::new();
    let mut prefs = HashMap::new();
    for (src, kind, value) in rows {
        if src == 0 {
            perms.insert(kind, value == "1");
        } else {
            prefs.insert(kind, value);
        }
    }
    Ok((perms, prefs))
}

/// A permission's value from a preloaded map, defaulting to `false` when absent
/// (C# `Permissions.FirstOrDefault(...)?.Value ?? false`).
fn perm(map: &HashMap<i32, bool>, kind: PermissionKind) -> bool {
    map.get(&i32::from(kind)).copied().unwrap_or(false)
}

/// A list-valued preference from a preloaded map, split on the stored `,`
/// delimiter (the same split `get_preference` does per-row).
fn pref(map: &HashMap<i32, String>, kind: PreferenceKind) -> Vec<String> {
    match map.get(&i32::from(kind)) {
        Some(v) if !v.is_empty() => v.split(',').map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

/// A list-valued preference parsed as [`Uuid`]s, discarding unparseable entries
/// (C# `GetPreferenceValues<Guid>`).
fn guid_pref(map: &HashMap<i32, String>, kind: PreferenceKind) -> Vec<Uuid> {
    pref(map, kind)
        .iter()
        .filter_map(|v| ferrofin_util::guid_extensions::parse_dotnet_guid(v))
        .collect()
}

async fn build_user_policy(
    pool: &sql::Pool,
    user: &UserEntity,
    user_uuid: Uuid,
    perms: &HashMap<i32, bool>,
    prefs: &HashMap<i32, String>,
) -> Result<UserPolicy, ServiceError> {
    let id = &user.id;

    let blocked_tags = pref(prefs, PreferenceKind::BlockedTags);
    let allowed_tags = pref(prefs, PreferenceKind::AllowedTags);
    let enabled_channels = guid_pref(prefs, PreferenceKind::EnabledChannels);
    let enabled_devices = pref(prefs, PreferenceKind::EnabledDevices);
    let enabled_folders = guid_pref(prefs, PreferenceKind::EnabledFolders);
    let content_deletion_folders = pref(prefs, PreferenceKind::EnableContentDeletionFromFolders);
    let blocked_channels = guid_pref(prefs, PreferenceKind::BlockedChannels);
    let blocked_media_folders = guid_pref(prefs, PreferenceKind::BlockedMediaFolders);
    let block_unrated_items = pref(prefs, PreferenceKind::BlockUnratedItems)
        .iter()
        .filter_map(|v| parse_unrated_item(v))
        .collect();

    Ok(UserPolicy {
        max_parental_rating: user.max_parental_rating_score.map(cast_i32),
        max_parental_sub_rating: user.max_parental_rating_sub_score.map(cast_i32),
        enable_user_preference_access: user.enable_user_preference_access,
        remote_client_bitrate_limit: user.remote_client_bitrate_limit.map_or(0, cast_i32),
        authentication_provider_id: user.authentication_provider_id.clone(),
        password_reset_provider_id: user.password_reset_provider_id.clone(),
        invalid_login_attempt_count: cast_i32(user.invalid_login_attempt_count),
        login_attempts_before_lockout: user.login_attempts_before_lockout.map_or(-1, cast_i32),
        max_active_sessions: cast_i32(user.max_active_sessions),
        is_administrator: perm(perms, PermissionKind::IsAdministrator),
        is_hidden: perm(perms, PermissionKind::IsHidden),
        is_disabled: perm(perms, PermissionKind::IsDisabled),
        enable_shared_device_control: perm(perms, PermissionKind::EnableSharedDeviceControl),
        enable_remote_access: perm(perms, PermissionKind::EnableRemoteAccess),
        enable_live_tv_management: perm(perms, PermissionKind::EnableLiveTvManagement),
        enable_live_tv_access: perm(perms, PermissionKind::EnableLiveTvAccess),
        enable_media_playback: perm(perms, PermissionKind::EnableMediaPlayback),
        enable_audio_playback_transcoding: perm(
            perms,
            PermissionKind::EnableAudioPlaybackTranscoding,
        ),
        enable_video_playback_transcoding: perm(
            perms,
            PermissionKind::EnableVideoPlaybackTranscoding,
        ),
        enable_content_deletion: perm(perms, PermissionKind::EnableContentDeletion),
        enable_content_downloading: perm(perms, PermissionKind::EnableContentDownloading),
        enable_sync_transcoding: perm(perms, PermissionKind::EnableSyncTranscoding),
        enable_media_conversion: perm(perms, PermissionKind::EnableMediaConversion),
        enable_all_channels: perm(perms, PermissionKind::EnableAllChannels),
        enable_all_devices: perm(perms, PermissionKind::EnableAllDevices),
        enable_all_folders: perm(perms, PermissionKind::EnableAllFolders),
        enable_remote_control_of_other_users: perm(
            perms,
            PermissionKind::EnableRemoteControlOfOtherUsers,
        ),
        enable_playback_remuxing: perm(perms, PermissionKind::EnablePlaybackRemuxing),
        force_remote_source_transcoding: perm(perms, PermissionKind::ForceRemoteSourceTranscoding),
        enable_public_sharing: perm(perms, PermissionKind::EnablePublicSharing),
        enable_collection_management: perm(perms, PermissionKind::EnableCollectionManagement),
        enable_subtitle_management: perm(perms, PermissionKind::EnableSubtitleManagement),
        enable_lyric_management: perm(perms, PermissionKind::EnableLyricManagement),
        access_schedules: crate::access_schedule_repository::list(pool, id, user_uuid).await?,
        blocked_tags,
        allowed_tags,
        enabled_channels,
        enabled_devices,
        enabled_folders,
        enable_content_deletion_from_folders: content_deletion_folders,
        sync_play_access: SyncPlayUserAccessType::from_stored(user.sync_play_access),
        blocked_channels: Some(blocked_channels),
        blocked_media_folders: Some(blocked_media_folders),
        block_unrated_items,
    })
}

/// Narrows a stored `i64` column to the DTO's `i32`, clamping on overflow.
fn cast_i32(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// Preserves the stored C# enum value, including unnamed integer values.
fn subtitle_mode_from_i32(value: i32) -> SubtitlePlaybackMode {
    SubtitlePlaybackMode::from_json_value(value)
}

/// Every permission flag a [`UserPolicy`] carries, paired with its
/// [`PermissionKind`] — the `SetPermission` list of `UpdatePolicyAsync`.
fn policy_permissions(policy: &UserPolicy) -> [(PermissionKind, bool); 24] {
    [
        (PermissionKind::IsAdministrator, policy.is_administrator),
        (PermissionKind::IsHidden, policy.is_hidden),
        (PermissionKind::IsDisabled, policy.is_disabled),
        (
            PermissionKind::EnableSharedDeviceControl,
            policy.enable_shared_device_control,
        ),
        (
            PermissionKind::EnableRemoteAccess,
            policy.enable_remote_access,
        ),
        (
            PermissionKind::EnableLiveTvManagement,
            policy.enable_live_tv_management,
        ),
        (
            PermissionKind::EnableLiveTvAccess,
            policy.enable_live_tv_access,
        ),
        (
            PermissionKind::EnableMediaPlayback,
            policy.enable_media_playback,
        ),
        (
            PermissionKind::EnableAudioPlaybackTranscoding,
            policy.enable_audio_playback_transcoding,
        ),
        (
            PermissionKind::EnableVideoPlaybackTranscoding,
            policy.enable_video_playback_transcoding,
        ),
        (
            PermissionKind::EnableContentDeletion,
            policy.enable_content_deletion,
        ),
        (
            PermissionKind::EnableContentDownloading,
            policy.enable_content_downloading,
        ),
        (
            PermissionKind::EnableSyncTranscoding,
            policy.enable_sync_transcoding,
        ),
        (
            PermissionKind::EnableMediaConversion,
            policy.enable_media_conversion,
        ),
        (
            PermissionKind::EnableAllChannels,
            policy.enable_all_channels,
        ),
        (PermissionKind::EnableAllDevices, policy.enable_all_devices),
        (PermissionKind::EnableAllFolders, policy.enable_all_folders),
        (
            PermissionKind::EnableRemoteControlOfOtherUsers,
            policy.enable_remote_control_of_other_users,
        ),
        (
            PermissionKind::EnablePlaybackRemuxing,
            policy.enable_playback_remuxing,
        ),
        (
            PermissionKind::EnableCollectionManagement,
            policy.enable_collection_management,
        ),
        (
            PermissionKind::EnableSubtitleManagement,
            policy.enable_subtitle_management,
        ),
        (
            PermissionKind::EnableLyricManagement,
            policy.enable_lyric_management,
        ),
        (
            PermissionKind::ForceRemoteSourceTranscoding,
            policy.force_remote_source_transcoding,
        ),
        (
            PermissionKind::EnablePublicSharing,
            policy.enable_public_sharing,
        ),
    ]
}

/// Parses a stored `BlockUnratedItems` entry into an [`UnratedItem`].
fn parse_unrated_item(value: &str) -> Option<UnratedItem> {
    crate::query_restrictions::parse_unrated(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_db;
    use ferrofin_common::cryptography::PasswordHash;

    /// `GetPreferenceValues<Guid>` trims each value and parses it as .NET
    /// parses a GUID: the padded and `(…)` forms count, `urn:uuid:` and junk
    /// do not.
    #[test]
    fn guid_preferences_parse_as_dotnet_does() {
        let id = Uuid::from_u128(0x785);
        let map = HashMap::from([(
            i32::from(PreferenceKind::OrderedViews),
            format!(" {id} ,({id}),urn:uuid:{id},junk"),
        )]);
        assert_eq!(guid_pref(&map, PreferenceKind::OrderedViews), vec![id, id]);
    }

    /// Session activity's stamp never moves `LastActivityDate` back (an
    /// earlier stamp writes nothing, `RowVersion` included), and a full save
    /// from an entity read before the stamp, older or never set, keeps it.
    #[tokio::test]
    async fn the_activity_stamp_never_moves_back_or_is_undone_by_a_save() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let read = mgr.create_user("synthetic-activity").await.unwrap();
        let id = Uuid::parse_str(&read.id).unwrap();
        let stored = || async { mgr.get_user_by_id(id).await.unwrap().unwrap() };
        let now = chrono::Utc::now();
        mgr.record_user_activity(&read, now).await.unwrap();
        let stamped = stored().await;
        assert_eq!(
            stamped.last_activity_date.map(|d| d.timestamp_micros()),
            Some(now.timestamp_micros())
        );

        mgr.record_user_activity(&read, now - chrono::Duration::minutes(5))
            .await
            .unwrap();
        let after = stored().await;
        assert_eq!(after.last_activity_date, stamped.last_activity_date);
        assert_eq!(after.row_version, stamped.row_version, "nothing written");

        for before in [Some(now - chrono::Duration::days(30)), None] {
            mgr.update_user(&UserEntity {
                last_activity_date: before,
                ..stored().await
            })
            .await
            .unwrap();
            assert_eq!(
                stored().await.last_activity_date,
                stamped.last_activity_date,
                "a save from {before:?} keeps the stamp"
            );
        }
    }

    #[tokio::test]
    async fn profile_image_tags_follow_upload_replacement_and_removal() {
        let db = test_db().await;
        let dir = tempfile::tempdir().unwrap();
        let processor = Arc::new(ferrofin_drawing::ImageProcessor::new(
            Arc::new(ferrofin_drawing::NullImageEncoder),
            dir.path().join("cache"),
        ));
        let current = Arc::new(std::sync::RwLock::new(dir.path().join("users")));
        let source = Arc::clone(&current);
        let mgr = FerrofinUserManager::new(db)
            .with_profile_image_dir(DirectoryPath::live(move || source.read().unwrap().clone()))
            .with_image_processor(Arc::clone(&processor) as _);
        let user = mgr.create_user("synthetic-avatar").await.unwrap();
        assert!(
            mgr.get_user_dto(&user, None)
                .await
                .unwrap()
                .primary_image_tag
                .is_none()
        );
        mgr.save_profile_image(&user, b"first image", "image/png", ".png")
            .await
            .unwrap();
        let first = mgr
            .get_user_dto(&user, None)
            .await
            .unwrap()
            .primary_image_tag
            .unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(
            mgr.get_user_dto(&user, None)
                .await
                .unwrap()
                .primary_image_tag
                .as_deref(),
            Some(first.as_str())
        );
        let replacement = dir.path().join("new-root/users");
        *current.write().unwrap() = replacement.clone();
        mgr.save_profile_image(&user, b"replacement", "image/jpeg", ".jpg")
            .await
            .unwrap();
        let second = mgr
            .get_user_dto(&user, None)
            .await
            .unwrap()
            .primary_image_tag
            .unwrap();
        assert_ne!(first, second);
        let info = mgr
            .get_profile_image(Uuid::parse_str(&user.id).unwrap())
            .await
            .unwrap()
            .unwrap();
        // Upstream layout: `{UserConfigurationDirectoryPath}/{Username}/profile{ext}`.
        assert_eq!(
            std::path::Path::new(&info.path),
            replacement.join("synthetic-avatar").join("profile.jpg")
        );
        // `GetImageCacheTag(User)`: the profile image's own path and its
        // `LastModified`, unlike an item image's tag (gl-849).
        assert_eq!(
            Some(second.clone()),
            ferrofin_traits::drawing::ImageProcessor::get_image_cache_tag_for_path(
                &*processor,
                &info.path,
                info.date_modified,
            )
            .await
            .unwrap()
        );
        assert!(std::path::Path::new(&info.path).is_file());
        assert!(
            dir.path()
                .join("users")
                .join("synthetic-avatar")
                .join("profile.png")
                .is_file()
        );
        mgr.clear_profile_image(&user).await.unwrap();
        assert!(
            mgr.get_user_dto(&user, None)
                .await
                .unwrap()
                .primary_image_tag
                .is_none()
        );
        // `DeleteUserImage` deletes the file too; clearing again (no row) is a no-op.
        assert!(!std::path::Path::new(&info.path).exists());
        mgr.clear_profile_image(&user).await.unwrap();
    }

    /// C# `File.Delete` throws `UnauthorizedAccessException` for a directory (or
    /// a permission error), which escapes `DeleteUserImage`'s `catch (IOException)`:
    /// the request fails and the row is kept.
    #[tokio::test]
    async fn clear_profile_image_keeps_the_row_when_the_file_cannot_be_deleted() {
        let db = test_db().await;
        let dir = tempfile::tempdir().unwrap();
        let mgr = FerrofinUserManager::new(db).with_profile_image_dir(dir.path().to_path_buf());
        let user = mgr.create_user("synthetic-undeletable").await.unwrap();
        mgr.save_profile_image(&user, b"x", "image/png", ".png")
            .await
            .unwrap();
        let path = dir.path().join("synthetic-undeletable/profile.png");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let err = mgr.clear_profile_image(&user).await.unwrap_err();
        assert!(matches!(err, ServiceError::Backend(_)), "{err:?}");
        let user_id = Uuid::parse_str(&user.id).unwrap();
        assert!(mgr.get_profile_image(user_id).await.unwrap().is_some());
    }

    /// Divergence from upstream: the avatar follows a rename, so a new user who
    /// takes the old name can neither overwrite nor delete the renamed user's image.
    #[tokio::test]
    async fn profile_image_follows_a_rename() {
        let db = test_db().await;
        let dir = tempfile::tempdir().unwrap();
        let mgr = FerrofinUserManager::new(db).with_profile_image_dir(dir.path().to_path_buf());
        let alice = mgr.create_user("synthetic-alice").await.unwrap();
        mgr.save_profile_image(&alice, b"alice", "image/png", ".png")
            .await
            .unwrap();
        let alice_id = Uuid::parse_str(&alice.id).unwrap();
        mgr.rename_user(alice_id, "synthetic-alice", "synthetic-alice.old")
            .await
            .unwrap();
        let moved = dir.path().join("synthetic-alice.old/profile.png");
        let info = mgr.get_profile_image(alice_id).await.unwrap().unwrap();
        assert_eq!(info.path, moved.to_string_lossy());
        assert!(!dir.path().join("synthetic-alice/profile.png").exists());

        let newcomer = mgr.create_user("synthetic-alice").await.unwrap();
        mgr.save_profile_image(&newcomer, b"newcomer", "image/png", ".png")
            .await
            .unwrap();
        mgr.clear_profile_image(&newcomer).await.unwrap();
        assert_eq!(std::fs::read(&moved).unwrap(), b"alice");
    }

    #[tokio::test]
    async fn profile_image_rejects_username_escaping_user_config_dir() {
        let db = test_db().await;
        let dir = tempfile::tempdir().unwrap();
        let mgr = FerrofinUserManager::new(db).with_profile_image_dir(dir.path().join("users"));
        let mut user = mgr.create_user("synthetic-escape").await.unwrap();
        // Usernames are validated on create/rename, but an adopted database is
        // not; C# `PostUserImage` re-checks containment before writing.
        user.username = "..".to_owned();
        let err = mgr
            .save_profile_image(&user, b"x", "image/png", ".png")
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidInput(ref m) if m == "Invalid user."));
        assert!(!dir.path().join("profile.png").exists());
        assert!(
            mgr.get_profile_image(Uuid::parse_str(&user.id).unwrap())
                .await
                .unwrap()
                .is_none()
        );
    }

    /// `UserManagerTests.ThrowIfInvalidUsername_*` (`[InlineData]` verbatim),
    /// then the word class .NET `\w` is: letters, nonspacing marks (a
    /// Devanagari virama, a decomposed acute), decimal digits and connector
    /// punctuation — not spacing marks, nor other numerics such as `²`, `½`
    /// or `Ⅻ`.
    #[rstest::rstest]
    #[case::upstream_valid_1("this_is_valid", true)]
    #[case::upstream_valid_2("this is also valid", true)]
    #[case::upstream_valid_3("0@_-' .", true)]
    #[case::upstream_valid_4("Aa0@_-' .+", true)]
    #[case::upstream_valid_5("thisisa+testemail@test.foo", true)]
    #[case::upstream_valid_6(
        "------@@@--+++----@@--abcdefghijklmn---------@----_-_-___-_ .9foo+",
        true
    )]
    #[case::upstream_invalid_1(" ", false)]
    #[case::upstream_invalid_2("", false)]
    #[case::upstream_invalid_3("special characters like & $ ? are not allowed", false)]
    #[case::upstream_invalid_4("thishasaspaceontheend ", false)]
    #[case::upstream_invalid_5(" thishasaspaceatthestart", false)]
    #[case::upstream_invalid_6(" thishasaspaceatbothends ", false)]
    #[case::upstream_invalid_7(" this has a space at both ends and inbetween ", false)]
    #[case::upstream_invalid_8(".", false)]
    #[case::upstream_invalid_9("..", false)]
    #[case::devanagari_virama("कृष्ण", true)]
    // ज़ुबैर: a nukta and two vowel signs, all nonspacing (`Mn`).
    #[case::devanagari_nukta("\u{91c}\u{93c}\u{941}\u{92c}\u{948}\u{930}", true)]
    // जो: the vowel sign O is a spacing mark (`Mc`), outside .NET's `\w`.
    #[case::devanagari_spacing_mark("\u{91c}\u{94b}", false)]
    #[case::decomposed_latin("Jose\u{301}", true)]
    #[case::connector_punctuation("a\u{203f}b", true)]
    #[case::superscript_digit("user²", false)]
    #[case::vulgar_fraction("half½", false)]
    #[case::roman_numeral("Louis Ⅻ", false)]
    #[case::tab("has\ttab", false)]
    #[case::trailing_no_break_space("a\u{a0}", false)]
    #[case::slash("bad/slash", false)]
    // .NET's `$` also matches before a final newline, so upstream admits
    // "alice\n"; Ferrofin does not port that.
    #[case::trailing_newline("alice\n", false)]
    fn valid_username_matches_the_upstream_regex(#[case] name: &str, #[case] valid: bool) {
        assert_eq!(valid_username(name), valid, "{name:?}");
    }

    // jellyfin-web refuses to initialize the Cast SDK when CastReceiverId is
    // empty, and then the cast menu lists no devices at all. A user row's value
    // is usually null (only set when the user explicitly picks one, and an
    // adopted Jellyfin database leaves it null), so the DTO resolves it against
    // the configured receivers — upstream `UserManager.GetUserDto`.
    #[tokio::test]
    async fn cast_receiver_id_resolves_against_the_configured_receivers() {
        let db = test_db().await;
        let dir = tempfile::tempdir().unwrap();
        let config: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager> = Arc::new(
            crate::configuration_manager::FerrofinServerConfigurationManager::load(
                crate::app_paths::test_paths(dir.path()),
            )
            .await
            .expect("config"),
        );
        let mgr = FerrofinUserManager::new(db.clone()).with_configuration(config);

        // Null (the norm) → the first configured receiver.
        assert_eq!(
            mgr.resolve_cast_receiver_id(None).await.as_deref(),
            Some("F007D354")
        );
        // Empty string counts as unset too.
        assert_eq!(
            mgr.resolve_cast_receiver_id(Some(String::new()))
                .await
                .as_deref(),
            Some("F007D354")
        );
        // An explicit, still-configured pick is preserved.
        assert_eq!(
            mgr.resolve_cast_receiver_id(Some("6F511C87".to_owned()))
                .await
                .as_deref(),
            Some("6F511C87")
        );
        // A receiver no longer in the list falls back to the first.
        assert_eq!(
            mgr.resolve_cast_receiver_id(Some("GONE".to_owned()))
                .await
                .as_deref(),
            Some("F007D354")
        );
        // Without a configuration seam the stored value is echoed unchanged.
        let bare = FerrofinUserManager::new(db);
        assert_eq!(bare.resolve_cast_receiver_id(None).await, None);
    }

    // v12.2 `UpdateConfigurationAsync`: "Only set cast receiver id if it is
    // passed in and it exists in the server config", else the stored one stays.
    #[rstest::rstest]
    #[case::configured(Some("F007D354"), Some("F007D354"))]
    #[case::null(None, Some("6F511C87"))]
    #[case::empty(Some(""), Some("6F511C87"))]
    #[case::not_configured(Some("GONE"), Some("6F511C87"))]
    #[case::case_differs(Some("6f511c87"), Some("6F511C87"))]
    #[tokio::test]
    async fn a_configuration_save_stores_only_a_configured_cast_receiver(
        #[case] sent: Option<&str>,
        #[case] stored: Option<&str>,
    ) {
        let db = test_db().await;
        let dir = tempfile::tempdir().unwrap();
        let config: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager> = Arc::new(
            crate::configuration_manager::FerrofinServerConfigurationManager::load(
                crate::app_paths::test_paths(dir.path()),
            )
            .await
            .expect("config"),
        );
        let mgr = FerrofinUserManager::new(db).with_configuration(config);
        let user = mgr.create_user("alice").await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("id");
        let save = |cast_receiver_id: Option<&str>| UserConfiguration {
            cast_receiver_id: cast_receiver_id.map(str::to_owned),
            ..UserConfiguration::default()
        };
        mgr.update_configuration(id, &save(Some("6F511C87")))
            .await
            .expect("pick a receiver");

        mgr.update_configuration(id, &save(sent))
            .await
            .expect("save");

        let user = mgr.get_user_by_id(id).await.expect("get").expect("present");
        assert_eq!(user.cast_receiver_id.as_deref(), stored);
    }

    #[tokio::test]
    async fn initialize_bootstraps_one_admin() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        mgr.initialize().await.expect("initialize");

        let users = mgr.get_users().await.expect("users");
        assert_eq!(users.len(), 1);
        assert!(
            has_permission(db.pool(), &users[0].id, PermissionKind::IsAdministrator)
                .await
                .expect("perm")
        );

        // Idempotent: a second call is a no-op.
        mgr.initialize().await.expect("initialize again");
        assert_eq!(mgr.get_users().await.expect("users").len(), 1);
    }

    /// A policy with every flag flipped away from the seeded default and every
    /// list populated — if `update_policy` dropped any field, the read-back
    /// would show the default instead.
    fn exhaustive_policy(user_id: Uuid) -> UserPolicy {
        UserPolicy {
            is_administrator: true,
            is_hidden: false,
            is_disabled: false,
            max_parental_rating: Some(12),
            max_parental_sub_rating: Some(3),
            blocked_tags: vec!["gore".to_owned()],
            allowed_tags: vec!["kids".to_owned()],
            enable_user_preference_access: false,
            access_schedules: vec![ferrofin_model::users::AccessSchedule {
                id: 0,
                user_id,
                day_of_week: ferrofin_model::users::DynamicDayOfWeek::Weekend,
                start_hour: 8.0,
                end_hour: 20.5,
            }],
            block_unrated_items: vec![
                ferrofin_model::data::UnratedItem::Movie,
                ferrofin_model::data::UnratedItem::LiveTvChannel,
            ],
            enable_remote_control_of_other_users: true,
            enable_shared_device_control: false,
            enable_remote_access: false,
            enable_live_tv_management: true,
            enable_live_tv_access: false,
            enable_media_playback: false,
            enable_audio_playback_transcoding: false,
            enable_video_playback_transcoding: false,
            enable_playback_remuxing: false,
            force_remote_source_transcoding: true,
            enable_content_deletion: true,
            enable_content_deletion_from_folders: vec!["/media/trash".to_owned()],
            enable_content_downloading: false,
            enable_sync_transcoding: false,
            enable_media_conversion: false,
            enabled_devices: vec!["device-1".to_owned()],
            enable_all_devices: false,
            enabled_channels: vec![Uuid::from_u128(0xC1)],
            enable_all_channels: false,
            enabled_folders: vec![Uuid::from_u128(0xF1), Uuid::from_u128(0xF2)],
            enable_all_folders: false,
            invalid_login_attempt_count: 2,
            login_attempts_before_lockout: 5,
            max_active_sessions: 4,
            enable_public_sharing: false,
            blocked_media_folders: Some(Vec::new()),
            blocked_channels: Some(Vec::new()),
            remote_client_bitrate_limit: 8_000_000,
            authentication_provider_id:
                "Jellyfin.Server.Implementations.Users.DefaultAuthenticationProvider".to_owned(),
            password_reset_provider_id:
                "Jellyfin.Server.Implementations.Users.DefaultPasswordResetProvider".to_owned(),
            sync_play_access: SyncPlayUserAccessType::JoinGroups,
            enable_collection_management: true,
            enable_subtitle_management: true,
            enable_lyric_management: true,
        }
    }

    #[tokio::test]
    async fn update_policy_persists_every_field_upstream_does() {
        // `UserManager.UpdatePolicyAsync`: every permission, the access schedules
        // and the list preferences — the library restrictions
        // (EnableAllFolders/EnabledFolders) and parental blocks among them.
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let user = mgr.create_user("erin").await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("uuid");
        let policy = exhaustive_policy(id);
        mgr.update_policy(id, &policy).await.expect("policy");

        let reloaded = mgr.get_user_by_id(id).await.expect("reload").expect("some");
        let mut read = mgr
            .get_user_dto(&reloaded, None)
            .await
            .expect("dto")
            .policy
            .expect("policy");
        // The schedule's row id is assigned by the database.
        assert_eq!(read.access_schedules.len(), 1);
        read.access_schedules[0].id = 0;
        assert_eq!(read, policy);

        // A second update REPLACES the schedules and lists (C# `Clear()` + re-add).
        let mut fewer = policy.clone();
        fewer.access_schedules.clear();
        fewer.enabled_folders = vec![Uuid::from_u128(0xF3)];
        fewer.enable_all_folders = true;
        mgr.update_policy(id, &fewer).await.expect("policy 2");
        let read = mgr
            .get_user_dto(&reloaded, None)
            .await
            .expect("dto")
            .policy
            .expect("policy");
        assert!(
            read.access_schedules.is_empty(),
            "{:?}",
            read.access_schedules
        );
        assert_eq!(read.enabled_folders, vec![Uuid::from_u128(0xF3)]);
        assert!(read.enable_all_folders);
    }

    #[rstest::rstest]
    #[case(-1, -1)]
    #[case(0, 3)]
    #[case(7, 7)]
    #[tokio::test]
    async fn update_policy_maps_login_attempts_like_upstream(
        #[case] sent: i32,
        #[case] stored: i32,
    ) {
        // "The default number of login attempts is 3, but ... it's sent as 0":
        // -1 is unlimited (NULL, read back as -1), 0 becomes 3.
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db);
        let user = mgr.create_user("finn").await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("uuid");
        let policy = UserPolicy {
            login_attempts_before_lockout: sent,
            ..UserPolicy::default()
        };
        mgr.update_policy(id, &policy).await.expect("policy");
        let reloaded = mgr.get_user_by_id(id).await.expect("reload").expect("some");
        let read = mgr
            .get_user_dto(&reloaded, None)
            .await
            .expect("dto")
            .policy
            .expect("policy");
        assert_eq!(read.login_attempts_before_lockout, stored);
    }

    #[tokio::test]
    async fn get_user_dto_projects_policy_and_config() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let user = mgr.create_user("dave").await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("uuid");

        // Persist the flat policy columns + the admin permission flag.
        let policy = UserPolicy {
            is_administrator: true,
            max_active_sessions: 3,
            ..UserPolicy::default()
        };
        mgr.update_policy(id, &policy).await.expect("policy");

        // Seed a list-valued preference directly (the read path parses Guids).
        let folder = Uuid::from_u128(0xF00D);
        crate::user_entity_ext::set_preference(
            &db,
            &user.id,
            PreferenceKind::EnabledFolders,
            &[folder.to_string()],
        )
        .await
        .expect("seed pref");

        let excluded = Uuid::from_u128(0xBEEF);
        let config = UserConfiguration {
            hide_played_in_latest: false,
            latest_items_excludes: vec![excluded],
            subtitle_mode: SubtitlePlaybackMode::Always,
            ..UserConfiguration::default()
        };
        mgr.update_configuration(id, &config).await.expect("config");

        let reloaded = mgr.get_user_by_id(id).await.expect("reload").expect("some");
        let dto = mgr
            .get_user_dto(&reloaded, Some("srv-1".to_owned()))
            .await
            .expect("dto");

        assert_eq!(dto.name.as_deref(), Some("dave"));
        assert_eq!(dto.id, id);
        assert_eq!(dto.server_id.as_deref(), Some("srv-1"));
        let dto_policy = dto.policy.expect("policy");
        assert!(dto_policy.is_administrator);
        assert_eq!(dto_policy.max_active_sessions, 3);
        assert_eq!(dto_policy.enabled_folders, vec![folder]);
        let dto_config = dto.configuration.expect("config");
        assert!(!dto_config.hide_played_in_latest);
        assert_eq!(dto_config.latest_items_excludes, vec![excluded]);
        assert_eq!(dto_config.subtitle_mode, SubtitlePlaybackMode::Always);
    }

    /// Creates `name` with `policy` saved, returning its id.
    async fn user_with_policy(mgr: &FerrofinUserManager, name: &str, policy: &UserPolicy) -> Uuid {
        let user = mgr.create_user(name).await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("uuid");
        mgr.update_policy(id, policy).await.expect("policy");
        id
    }

    /// How many users the stored policies make administrators.
    async fn administrators(mgr: &FerrofinUserManager) -> usize {
        let mut count = 0;
        for user in mgr.get_users().await.expect("users") {
            let dto = mgr.get_user_dto(&user, None).await.expect("dto");
            count += usize::from(dto.policy.is_some_and(|p| p.is_administrator));
        }
        count
    }

    /// gl-186: the two administrators demote each other at once. The guard
    /// is read inside the writing transaction, so the second save sees the
    /// first one's demotion and is refused: one administrator remains. Read
    /// before the transaction, both saves passed and none was left.
    #[tokio::test]
    async fn concurrent_demotions_cannot_remove_the_last_administrator() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let admin = UserPolicy {
            is_administrator: true,
            ..UserPolicy::default()
        };
        let a = user_with_policy(&mgr, "admin-a", &admin).await;
        let b = user_with_policy(&mgr, "admin-b", &admin).await;
        assert_eq!(administrators(&mgr).await, 2);

        let demoted = UserPolicy::default();
        let (first, second) = tokio::join!(
            mgr.update_policy_guarded(a, &demoted),
            mgr.update_policy_guarded(b, &demoted)
        );
        let refused: Vec<_> = [&first, &second]
            .into_iter()
            .filter_map(|r| r.as_ref().err())
            .collect();
        assert_eq!(
            refused.len(),
            1,
            "exactly one demotion goes through: {first:?} {second:?}"
        );
        assert!(
            matches!(refused[0], ServiceError::Forbidden(m)
                if m == "There must be at least one user in the system with administrative access."),
            "{refused:?}"
        );
        assert_eq!(administrators(&mgr).await, 1);
    }

    /// The guarded save refuses what `UserController.UpdateUserPolicy`
    /// refuses, saves nothing then, and reports a disable so the caller can
    /// revoke the user's tokens.
    #[tokio::test]
    async fn the_guarded_policy_save_refuses_like_upstream_and_reports_a_disable() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let admin = user_with_policy(
            &mgr,
            "only-admin",
            &UserPolicy {
                is_administrator: true,
                ..UserPolicy::default()
            },
        )
        .await;
        let viewer = user_with_policy(&mgr, "viewer", &UserPolicy::default()).await;

        let refused = mgr
            .update_policy_guarded(
                admin,
                &UserPolicy {
                    is_administrator: true,
                    is_disabled: true,
                    ..UserPolicy::default()
                },
            )
            .await;
        assert!(
            matches!(&refused, Err(ServiceError::Forbidden(m)) if m == "Administrators cannot be disabled."),
            "{refused:?}"
        );
        let refused = mgr
            .update_policy_guarded(admin, &UserPolicy::default())
            .await;
        assert!(
            matches!(refused, Err(ServiceError::Forbidden(_))),
            "{refused:?}"
        );
        assert_eq!(
            administrators(&mgr).await,
            1,
            "a refused save writes nothing"
        );

        let disable = UserPolicy {
            is_disabled: true,
            ..UserPolicy::default()
        };
        let saved = mgr
            .update_policy_guarded(viewer, &disable)
            .await
            .expect("disable");
        assert!(saved.newly_disabled);
        let again = mgr
            .update_policy_guarded(viewer, &disable)
            .await
            .expect("save again");
        assert!(
            !again.newly_disabled,
            "an already disabled user is not disabled again"
        );

        let missing = mgr.update_policy_guarded(Uuid::new_v4(), &disable).await;
        assert!(
            matches!(missing, Err(ServiceError::NotFound(_))),
            "{missing:?}"
        );
    }

    /// The last-enabled-user guard counts, inside the save, the users with no
    /// `IsDisabled` permission set. Upstream never lets an administrator be
    /// disabled, so reaching one enabled user takes the unguarded save: here
    /// the only administrator is disabled, which leaves the viewer.
    #[tokio::test]
    async fn the_last_enabled_user_cannot_be_disabled_inside_the_save() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        user_with_policy(
            &mgr,
            "disabled-admin",
            &UserPolicy {
                is_administrator: true,
                is_disabled: true,
                ..UserPolicy::default()
            },
        )
        .await;
        let viewer = user_with_policy(&mgr, "viewer", &UserPolicy::default()).await;

        let refused = mgr
            .update_policy_guarded(
                viewer,
                &UserPolicy {
                    is_disabled: true,
                    ..UserPolicy::default()
                },
            )
            .await;
        assert!(
            matches!(&refused, Err(ServiceError::Forbidden(m))
                if m == "There must be at least one enabled user in the system."),
            "{refused:?}"
        );
        let viewer = mgr
            .get_user_by_id(viewer)
            .await
            .expect("load")
            .expect("some");
        let dto = mgr.get_user_dto(&viewer, None).await.expect("dto");
        assert!(
            dto.policy.is_some_and(|p| !p.is_disabled),
            "nothing was saved"
        );

        // A second enabled user lifts the guard.
        user_with_policy(&mgr, "second", &UserPolicy::default()).await;
        let saved = mgr
            .update_policy_guarded(
                Uuid::parse_str(&viewer.id).expect("uuid"),
                &UserPolicy {
                    is_disabled: true,
                    ..UserPolicy::default()
                },
            )
            .await
            .expect("disable with another enabled user left");
        assert!(saved.newly_disabled);
    }

    /// Jellyfin 12 no longer reports a user's password state (PR 14950):
    /// `UserManager.GetUserDto` assigns neither `HasPassword` nor
    /// `HasConfiguredPassword`, so every user reads their `[Obsolete]` defaults
    /// (`true`, `true`, and `false` for the easy password). A passwordless user
    /// is no longer told apart, not even on the anonymous `/Users/Public` list.
    #[tokio::test]
    async fn get_user_dto_does_not_reveal_whether_a_user_has_a_password() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let passwordless = mgr.create_user("nopass").await.expect("create");
        assert!(
            passwordless.password.is_none(),
            "a new user has no password"
        );
        let with_password = mgr.create_user("haspass").await.expect("create");
        let id = Uuid::parse_str(&with_password.id).expect("uuid");
        mgr.change_password(id, "secret").await.expect("password");
        let with_password = mgr.get_user_by_id(id).await.expect("reload").expect("some");
        assert!(with_password.password.is_some());

        for user in [&passwordless, &with_password] {
            let dto = mgr.get_user_dto(user, None).await.expect("dto");
            assert_eq!(dto.has_password, Some(true), "{}", user.username);
            assert_eq!(dto.has_configured_password, Some(true), "{}", user.username);
            assert_eq!(
                dto.has_configured_easy_password,
                Some(false),
                "{}",
                user.username
            );
        }
    }

    #[tokio::test]
    async fn get_user_dto_cache_hits_and_invalidates() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let user = mgr.create_user("erin").await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("uuid");

        // First build populates the cache; a repeat with the same entity hits it.
        let first = mgr.get_user_dto(&user, None).await.expect("dto");
        assert_eq!(mgr.auth_cache.get_user_dto(&user), Some(first.clone()));
        assert_eq!(
            mgr.auth_cache.latest_items_excludes(&user),
            Some(Vec::new()),
            "the list read hits the same cached DTO"
        );
        let second = mgr.get_user_dto(&user, None).await.expect("dto again");
        assert_eq!(second, first);

        // A caller-supplied server id overrides the hit without poisoning the
        // cached (caller-independent) copy.
        let named = mgr
            .get_user_dto(&user, Some("srv-9".to_owned()))
            .await
            .expect("dto srv");
        assert_eq!(named.server_id.as_deref(), Some("srv-9"));
        assert!(
            mgr.auth_cache
                .get_user_dto(&user)
                .expect("cached")
                .server_id
                .is_none()
        );

        // A policy mutation clears the cache — the next DTO sees it immediately.
        let policy = UserPolicy {
            is_hidden: true,
            ..UserPolicy::default()
        };
        mgr.update_policy(id, &policy).await.expect("policy");
        assert!(
            mgr.auth_cache.get_user_dto(&user).is_none(),
            "mutation cleared the DTO cache"
        );
        let after = mgr.get_user_dto(&user, None).await.expect("dto after");
        assert!(after.policy.expect("policy").is_hidden);

        // An entity whose row changed since caching misses on equality.
        let mut renamed = user.clone();
        renamed.username = "erin2".to_owned();
        assert!(mgr.auth_cache.get_user_dto(&renamed).is_none());
        assert!(
            mgr.auth_cache.latest_items_excludes(&renamed).is_none(),
            "the list read checks the entity the DTO was built from too"
        );
        let fresh = mgr.get_user_dto(&renamed, None).await.expect("dto renamed");
        assert_eq!(fresh.name.as_deref(), Some("erin2"));
    }

    /// `/Items/Latest` and `/UserItems/Resume` read one list off the user's
    /// configuration. The read answers what `get_user_dto` would, from a cold
    /// cache and from a warm one, and follows a configuration change.
    #[tokio::test]
    async fn latest_items_excludes_reads_the_configuration_get_user_dto_builds() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let user = mgr.create_user("fern").await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("uuid");
        let excluded = vec![Uuid::from_u128(0xa1), Uuid::from_u128(0xa2)];
        let config = UserConfiguration {
            latest_items_excludes: excluded.clone(),
            ..mgr
                .get_user_dto(&user, None)
                .await
                .expect("dto")
                .configuration
                .expect("configuration")
        };
        mgr.update_configuration(id, &config).await.expect("update");

        // Cold: the update cleared the cache, so this read builds and caches.
        assert!(mgr.auth_cache.get_user_dto(&user).is_none());
        assert_eq!(
            mgr.latest_items_excludes(&user).await.expect("cold read"),
            excluded
        );
        assert!(
            mgr.auth_cache.get_user_dto(&user).is_some(),
            "a cold read leaves the DTO cached for the next request"
        );
        // Warm: the same answer from the cached DTO.
        assert_eq!(
            mgr.latest_items_excludes(&user).await.expect("warm read"),
            excluded
        );

        let cleared = UserConfiguration {
            latest_items_excludes: Vec::new(),
            ..config
        };
        mgr.update_configuration(id, &cleared).await.expect("clear");
        assert_eq!(
            mgr.latest_items_excludes(&user)
                .await
                .expect("after change"),
            Vec::<Uuid>::new()
        );
    }

    #[rstest::rstest]
    #[case("münchen", "MÜNCHEN")]
    #[case("Ñoño", "ÑOÑO")]
    #[case("σς", "ΣΣ")]
    #[case("ᾀ", "ᾈ")]
    #[case("Привет", "ПРИВЕТ")]
    #[case("𐐨", "𐐀")]
    #[tokio::test]
    async fn unicode_login_create_rename_and_update(#[case] name: &str, #[case] variant: &str) {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let user = mgr.create_user(name).await.unwrap();
        let id = Uuid::parse_str(&user.id).unwrap();
        mgr.change_password(id, "unicode-test-password")
            .await
            .unwrap();
        let authenticated = mgr
            .authenticate_user(variant, "unicode-test-password", "127.0.0.1", true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(authenticated.id, user.id);
        assert!(matches!(
            mgr.create_user(variant).await,
            Err(ServiceError::InvalidInput(_))
        ));
        let other = mgr.create_user("other").await.unwrap();
        assert!(matches!(
            mgr.rename_user(Uuid::parse_str(&other.id).unwrap(), "other", variant)
                .await,
            Err(ServiceError::InvalidInput(_))
        ));
        mgr.rename_user(id, name, "temporary").await.unwrap();
        assert!(mgr.get_user_by_name(variant).await.unwrap().is_none());
        mgr.rename_user(id, "temporary", variant).await.unwrap();
        assert_eq!(
            mgr.get_user_by_name(name).await.unwrap().unwrap().id,
            user.id
        );
        let mut updated = mgr.get_user_by_id(id).await.unwrap().unwrap();
        updated.username = format!("{name}2");
        mgr.update_user(&updated).await.unwrap();
        assert_eq!(
            mgr.get_user_by_name(&format!("{variant}2"))
                .await
                .unwrap()
                .unwrap()
                .id,
            user.id
        );
    }

    /// A name with a NUL character is not the account without it.
    #[tokio::test]
    async fn a_name_with_a_nul_character_is_no_account() {
        let mgr = FerrofinUserManager::new(test_db().await);
        let alice = mgr.create_user("alice").await.unwrap();
        let id = Uuid::parse_str(&alice.id).unwrap();
        mgr.change_password(id, "nul-test-password").await.unwrap();
        assert!(mgr.get_user_by_name("alice").await.unwrap().is_some());
        for name in ["\0alice", "al\0ice", "alice\0"] {
            assert_eq!(mgr.get_user_by_name(name).await.unwrap(), None, "{name:?}");
            let signed_in = mgr
                .authenticate_user(name, "nul-test-password", "127.0.0.1", true)
                .await;
            assert!(
                matches!(signed_in, Err(ServiceError::Unauthorized(_))),
                "{name:?}: {signed_in:?}"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_unicode_creates_allow_only_one_account() {
        let mgr = FerrofinUserManager::new(test_db().await);
        let (a, b) = tokio::join!(mgr.create_user("münchen"), mgr.create_user("MÜNCHEN"));
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        let error = a.err().or_else(|| b.err()).unwrap();
        assert!(matches!(error, ServiceError::InvalidInput(_)));
        assert_eq!(mgr.get_users().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn general_user_updates_cannot_take_another_normalized_name() {
        let mgr = FerrofinUserManager::new(test_db().await);
        let first = mgr.create_user("münchen").await.unwrap();
        let mut second = mgr.create_user("different").await.unwrap();
        second.username = "MÜNCHEN".to_owned();
        assert!(matches!(
            mgr.update_user(&second).await,
            Err(ServiceError::InvalidInput(_))
        ));
        assert_eq!(
            mgr.get_user_by_name("MÜNCHEN").await.unwrap().unwrap().id,
            first.id
        );
        assert_eq!(
            mgr.get_user_by_name("different").await.unwrap().unwrap().id,
            second.id
        );
    }

    #[rstest::rstest]
    #[case("i", "ı")]
    #[case("i", "İ")]
    #[case("straße", "STRASSE")]
    #[case("ß", "ẞ")]
    #[case("a", "а")]
    #[tokio::test]
    async fn unicode_distinct_accounts_do_not_alias(#[case] first: &str, #[case] second: &str) {
        let mgr = FerrofinUserManager::new(test_db().await);
        let a = mgr.create_user(first).await.unwrap();
        let b = mgr.create_user(second).await.unwrap();
        assert_ne!(a.id, b.id);
        assert_eq!(mgr.get_user_by_name(first).await.unwrap().unwrap().id, a.id);
        assert_eq!(
            mgr.get_user_by_name(second).await.unwrap().unwrap().id,
            b.id
        );
    }

    #[tokio::test]
    async fn create_rename_and_duplicate_guard() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db);

        let user = mgr.create_user("alice").await.expect("create");
        assert_eq!(user.username, "alice");
        assert_eq!(user.authentication_provider_id, DEFAULT_AUTH_PROVIDER_ID);
        // Jellyfin User defaults: Latest hides played, and no Cast receiver id
        // (the constructor sets none; the DTO resolves it to the first
        // configured receiver).
        assert!(user.hide_played_in_latest);
        assert_eq!(user.cast_receiver_id, None);

        // Duplicate (case-insensitive) is rejected with Jellyfin's
        // ArgumentException text — a 400, never the index's constraint error.
        for variant in ["ALICE", "Alice", "aLiCe"] {
            match mgr.create_user(variant).await {
                Err(ServiceError::InvalidInput(msg)) => assert_eq!(
                    msg,
                    format!("A user with the name '{variant}' already exists.")
                ),
                other => panic!("{variant}: expected InvalidInput, got {other:?}"),
            }
        }

        let id = Uuid::parse_str(&user.id).expect("uuid");
        mgr.rename_user(id, "alice", "bob").await.expect("rename");
        assert_eq!(
            mgr.get_user_by_name("bob")
                .await
                .expect("by name")
                .expect("some")
                .username,
            "bob"
        );

        // Invalid new name rejected.
        assert!(matches!(
            mgr.rename_user(id, "bob", "..").await,
            Err(ServiceError::InvalidInput(_))
        ));

        // Renaming onto a case-variant of ANOTHER user's name is the same 400.
        let carol = mgr.create_user("carol").await.expect("create carol");
        let carol_id = Uuid::parse_str(&carol.id).expect("uuid");
        match mgr.rename_user(carol_id, "carol", "BOB").await {
            Err(ServiceError::InvalidInput(msg)) => {
                assert_eq!(msg, "A user with the name 'BOB' already exists.");
            }
            other => panic!("expected InvalidInput, got {other:?}"),
        }
        // A user may still change their own name's case (12.0 excludes the
        // user's own row from the clash check).
        mgr.rename_user(id, "bob", "Bob").await.expect("recase");
        let recased = mgr.get_user_by_id(id).await.expect("by id").expect("some");
        assert_eq!(recased.username, "Bob");
        assert_eq!(recased.normalized_username, "BOB");
    }

    /// The stored lookup key is `ToUpperInvariant` of the name and every
    /// by-name path matches on it — so a non-ASCII name is found under any
    /// casing, and the row carries the key the lookups compute.
    #[tokio::test]
    async fn usernames_are_matched_on_the_invariant_uppercase_key() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());

        let user = mgr.create_user("münchen").await.expect("create");
        assert_eq!(user.normalized_username, "MÜNCHEN");
        for spelling in ["münchen", "MÜNCHEN", "München"] {
            let found = mgr
                .get_user_by_name(spelling)
                .await
                .expect("by name")
                .unwrap_or_else(|| panic!("{spelling} must resolve"));
            assert_eq!(found.id, user.id);
        }
        assert!(matches!(
            mgr.create_user("MÜNCHEN").await,
            Err(ServiceError::InvalidInput(_))
        ));
        // `ß` has no one-character uppercase: the key keeps it, so "straße"
        // and "strasse" are two different users — exactly as in .NET.
        let strasse = mgr.create_user("straße").await.expect("create ß");
        assert_eq!(strasse.normalized_username, "STRAßE");
        assert!(mgr.create_user("strasse").await.is_ok());

        // Login goes through the same key.
        let id = Uuid::parse_str(&user.id).expect("uuid");
        mgr.change_password(id, "pw").await.expect("set pw");
        let ok = mgr
            .authenticate_user("MÜNCHEN", "pw", "127.0.0.1", true)
            .await
            .expect("auth");
        assert!(ok.is_some());
    }

    #[tokio::test]
    async fn change_password_then_authenticate() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db);
        let user = mgr.create_user("carol").await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("uuid");

        mgr.change_password(id, "s3cret").await.expect("set pw");

        let ok = mgr
            .authenticate_user("carol", "s3cret", "127.0.0.1", true)
            .await
            .expect("auth ok");
        assert!(ok.is_some());
        assert!(ok.unwrap().last_login_date.is_some());

        // Wrong password: not an error, but None.
        let bad = mgr
            .authenticate_user("carol", "nope", "127.0.0.1", true)
            .await
            .expect("auth call");
        assert!(bad.is_none());

        // Unknown user: unauthorized.
        assert!(matches!(
            mgr.authenticate_user("nobody", "x", "127.0.0.1", true)
                .await,
            Err(ServiceError::Unauthorized(_))
        ));
    }

    /// A successful login re-hashes a legacy hash with the current default, as
    /// upstream `DefaultAuthenticationProvider.Authenticate` does ("Migrate old
    /// hashes to the new default"); a failed one leaves it alone.
    #[tokio::test]
    async fn login_upgrades_a_legacy_password_hash() {
        // PBKDF2-HMAC-SHA1, 1000 iterations, 32-byte key, of "legacy-pw".
        const LEGACY: &str = "$PBKDF2$iterations=1000$69F420AABBCCDDEEFF00112233445566$\
            28A5D139D2C7C66286E60F053FD55AFE9DAA7A94D4A45B84B8E08479F4D3122E";
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        let user = mgr.create_user("erin").await.expect("create");
        let id = Uuid::parse_str(&user.id).expect("uuid");
        user_repository::set_password(db.writer(), &user.id, Some(LEGACY))
            .await
            .expect("seed legacy hash");
        let stored = || async {
            mgr.get_user_by_id(id)
                .await
                .expect("read")
                .and_then(|user| user.password)
                .expect("password")
        };

        let bad = mgr
            .authenticate_user("erin", "wrong", "127.0.0.1", true)
            .await
            .expect("auth call");
        assert!(bad.is_none());
        assert_eq!(stored().await, LEGACY, "a failed login keeps the hash");

        let ok = mgr
            .authenticate_user("erin", "legacy-pw", "127.0.0.1", true)
            .await
            .expect("auth ok");
        assert!(ok.is_some());
        let upgraded = PasswordHash::parse(&stored().await).expect("parse");
        assert!(
            DefaultAuthenticationProvider::new().hash_is_current(&upgraded),
            "upgraded to the current default: {upgraded}"
        );
        assert!(
            mgr.authenticate_user("erin", "legacy-pw", "127.0.0.1", true)
                .await
                .expect("auth again")
                .is_some(),
            "the upgraded hash still verifies"
        );
    }

    #[tokio::test]
    async fn admin_password_may_not_be_emptied() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db.clone());
        mgr.initialize().await.expect("init");
        let admin = mgr.get_first_user().await.expect("first").expect("some");
        let id = Uuid::parse_str(&admin.id).expect("uuid");
        assert!(matches!(
            mgr.change_password(id, "   ").await,
            Err(ServiceError::InvalidInput(_))
        ));
    }

    /// A login attempt that does not lock the account changes only that user's
    /// own row, so it drops only that user's cached auth: a failed or a
    /// successful login for one user leaves every other user's cached token
    /// and DTO in place, and a failed password stream cannot keep the whole
    /// cache cold.
    #[tokio::test]
    async fn a_login_attempt_invalidates_only_that_users_cached_auth() {
        let db = test_db().await;
        let cache = Arc::new(crate::auth_cache::AuthCache::default());
        let mgr = FerrofinUserManager::new(db).with_auth_cache(Arc::clone(&cache));
        let tried = mgr.create_user("tried").await.unwrap();
        let other = mgr.create_user("other").await.unwrap();
        mgr.change_password(Uuid::parse_str(&tried.id).unwrap(), "secret")
            .await
            .unwrap();
        let tried = mgr
            .get_user_by_id(Uuid::parse_str(&tried.id).unwrap())
            .await
            .unwrap()
            .unwrap();
        let cache_both = || {
            let generation = cache.generation();
            for (token, user) in [("tried-token", &tried), ("other-token", &other)] {
                let device = ferrofin_db::entities::security::DeviceEntity {
                    id: 1,
                    access_token: token.to_owned(),
                    app_name: "app".into(),
                    app_version: "1.0".into(),
                    date_created: chrono::Utc::now(),
                    date_last_activity: chrono::Utc::now(),
                    date_modified: chrono::Utc::now(),
                    device_id: token.to_owned(),
                    device_name: "Device".into(),
                    is_active: true,
                    user_id: user.id.clone(),
                };
                cache.put(
                    generation,
                    token,
                    device,
                    Some(Arc::new(user.clone())),
                    None,
                );
                cache.put_user_dto(generation, user, UserDto::default());
            }
        };

        cache_both();
        assert!(
            mgr.authenticate_user("tried", "wrong", "127.0.0.1", true)
                .await
                .unwrap()
                .is_none()
        );
        assert!(cache.get("other-token").is_some(), "another user's token");
        assert!(cache.get_user_dto(&other).is_some(), "another user's DTO");
        assert!(cache.get("tried-token").is_none(), "the tried user's token");
        assert!(cache.get_user_dto(&tried).is_none(), "the tried user's DTO");

        cache_both();
        assert!(
            mgr.authenticate_user("tried", "secret", "127.0.0.1", true)
                .await
                .unwrap()
                .is_some()
        );
        assert!(cache.get("other-token").is_some(), "another user's token");
        assert!(cache.get_user_dto(&other).is_some(), "another user's DTO");
        assert!(cache.get("tried-token").is_none(), "the tried user's token");
        assert!(cache.get_user_dto(&tried).is_none(), "the tried user's DTO");

        // A failure that locks the account out still clears everyone: the
        // lock must not wait for any cached resolution to expire.
        let tried_id = Uuid::parse_str(&tried.id).unwrap();
        mgr.update_policy(
            tried_id,
            &UserPolicy {
                login_attempts_before_lockout: 1,
                ..UserPolicy::default()
            },
        )
        .await
        .unwrap();
        cache_both();
        assert!(
            mgr.authenticate_user("tried", "wrong", "127.0.0.1", true)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            cache.get("other-token").is_none(),
            "a lockout clears everyone"
        );
    }

    #[rstest::rstest]
    #[case(0, Some(3))]
    #[case(-1, None)]
    #[case(-2, Some(1))]
    #[case(2, Some(2))]
    #[tokio::test]
    async fn saved_lockout_sentinels_are_enforced(
        #[case] threshold: i32,
        #[case] locked_at: Option<i64>,
    ) {
        let db = test_db().await;
        // Upstream's lockout, not Ferrofin's backoff, whose wait would slow
        // the final login.
        let mgr = FerrofinUserManager::new(db).with_login_backoff(LoginBackoffSettings {
            attempts: 0,
            ..LoginBackoffSettings::DEFAULT
        });
        let user = mgr.create_user("sentinel").await.unwrap();
        let uid = Uuid::parse_str(&user.id).unwrap();
        let mut policy = UserPolicy {
            login_attempts_before_lockout: threshold,
            ..UserPolicy::default()
        };
        mgr.update_policy(uid, &policy).await.unwrap();
        for attempt in 1..=5 {
            let result = mgr
                .authenticate_user("sentinel", "wrong", "127.0.0.1", true)
                .await;
            if locked_at.is_some_and(|limit| attempt > limit) {
                assert!(matches!(result, Err(ServiceError::Forbidden(_))));
            } else {
                assert!(result.unwrap().is_none());
            }
        }
        let user = mgr.get_user_by_id(uid).await.unwrap().unwrap();
        assert_eq!(user.invalid_login_attempt_count, locked_at.unwrap_or(5));
        assert_eq!(
            mgr.get_user_dto(&user, None)
                .await
                .unwrap()
                .policy
                .unwrap()
                .is_disabled,
            locked_at.is_some()
        );
        policy.is_disabled = false;
        policy.invalid_login_attempt_count = 0;
        mgr.update_policy(uid, &policy).await.unwrap();
        assert!(
            mgr.authenticate_user("sentinel", "", "127.0.0.1", true)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[rstest::rstest]
    #[case(-1, 24)]
    #[case(5, 5)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_failures_do_not_lose_counts(
        #[case] threshold: i32,
        #[case] expected: i64,
    ) {
        let db = test_db().await;
        // Upstream's counter, not Ferrofin's backoff, which would refuse most
        // of these before they count.
        let mgr = FerrofinUserManager::new(db).with_login_backoff(LoginBackoffSettings {
            attempts: 0,
            ..LoginBackoffSettings::DEFAULT
        });
        let user = mgr.create_user("concurrent").await.unwrap();
        let uid = Uuid::parse_str(&user.id).unwrap();
        mgr.update_policy(
            uid,
            &UserPolicy {
                login_attempts_before_lockout: threshold,
                ..UserPolicy::default()
            },
        )
        .await
        .unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(24));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..24 {
            let mgr = mgr.clone();
            let barrier = barrier.clone();
            tasks.spawn(async move {
                barrier.wait().await;
                mgr.authenticate_user("concurrent", "wrong", "127.0.0.1", true)
                    .await
            });
        }
        while let Some(result) = tasks.join_next().await {
            assert!(matches!(
                result.unwrap(),
                Ok(None) | Err(ServiceError::Forbidden(_))
            ));
        }
        let user = mgr.get_user_by_id(uid).await.unwrap().unwrap();
        assert_eq!(user.invalid_login_attempt_count, expected);
    }

    #[tokio::test]
    async fn lockout_disables_after_threshold() {
        #[derive(Default)]
        struct RecordingActivity {
            entries: std::sync::Mutex<Vec<ferrofin_traits::activity::ActivityLogCreate>>,
        }
        #[async_trait::async_trait]
        impl ferrofin_traits::activity::ActivityManager for RecordingActivity {
            async fn get_paged_result(
                &self,
                _query: &ferrofin_traits::activity::ActivityLogQuery,
            ) -> Result<
                ferrofin_model::querying::QueryResult<ferrofin_model::activity::ActivityLogEntry>,
                ServiceError,
            > {
                unimplemented!()
            }
            async fn create_entry(
                &self,
                entry: ferrofin_traits::activity::ActivityLogCreate,
            ) -> Result<(), ServiceError> {
                self.entries.lock().unwrap().push(entry);
                Ok(())
            }
            async fn clean(
                &self,
                _before: chrono::DateTime<chrono::Utc>,
            ) -> Result<u64, ServiceError> {
                Ok(0)
            }
        }

        let db = test_db().await;
        let activity = Arc::new(RecordingActivity::default());
        // The entry is in the server UI culture (`UserLockedOutWithName`).
        let mgr = FerrofinUserManager::new(db.clone())
            .with_activity(activity.clone())
            .with_localization(Arc::new(
                crate::localization_manager::LocalizationManager::default().with_ui_culture("fr"),
            ));
        let user = mgr.create_user("dan").await.expect("create");
        mgr.change_password(Uuid::parse_str(&user.id).expect("uuid"), "pw")
            .await
            .expect("pw");

        // Lockout after 2 failures.
        sql::query(r#"UPDATE "Users" SET "LoginAttemptsBeforeLockout" = 2 WHERE "Id" = ?1"#)
            .bind(&user.id)
            .execute(db.writer())
            .await
            .expect("set threshold");

        assert!(
            mgr.authenticate_user("dan", "bad", "127.0.0.1", true)
                .await
                .expect("call")
                .is_none()
        );
        assert!(
            mgr.authenticate_user("dan", "bad", "127.0.0.1", true)
                .await
                .expect("call")
                .is_none()
        );

        // The lockout is an Error-severity dashboard Alert, not just a log line
        // (port of `UserLockedOutLogger`), after the password set above
        // (`UserPasswordChangedLogger`).
        {
            let entries = activity.entries.lock().unwrap();
            assert_eq!(
                entries.len(),
                2,
                "password and lockout entries: {entries:?}"
            );
            assert_eq!(entries[0].type_, "UserPasswordChanged");
            assert_eq!(
                entries[0].name,
                "Le mot de passe pour l'utilisateur dan a été modifié"
            );
            assert_eq!(
                entries[0].severity,
                ferrofin_model::activity::LogLevel::Information
            );
            assert_eq!(entries[1].type_, "UserLockedOut");
            assert_eq!(entries[1].name, "L'utilisateur dan a été verrouillé");
            assert_eq!(
                entries[1].severity,
                ferrofin_model::activity::LogLevel::Error
            );
        }

        assert!(
            has_permission(db.pool(), &user.id, PermissionKind::IsDisabled)
                .await
                .expect("perm")
        );
        // Once disabled, neither a correct nor incorrect password may log in
        // or mutate the persisted lockout counter.
        for password in ["pw", "bad"] {
            assert!(matches!(
                mgr.authenticate_user("dan", password, "127.0.0.1", true)
                    .await,
                Err(ServiceError::Forbidden(_))
            ));
            assert_eq!(
                mgr.get_user_by_name("dan")
                    .await
                    .unwrap()
                    .unwrap()
                    .invalid_login_attempt_count,
                2
            );
        }
    }

    #[tokio::test]
    async fn delete_guards_last_user_and_last_admin() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db);
        mgr.initialize().await.expect("init");
        let admin = mgr.get_first_user().await.expect("first").expect("some");
        let admin_id = Uuid::parse_str(&admin.id).expect("uuid");

        // Only user: cannot delete.
        assert!(matches!(
            mgr.delete_user(admin_id).await,
            Err(ServiceError::InvalidInput(_))
        ));

        // Add a second (non-admin) user: still cannot delete the only admin.
        let other = mgr.create_user("erin").await.expect("create");
        let other_id = Uuid::parse_str(&other.id).expect("uuid");
        assert!(matches!(
            mgr.delete_user(admin_id).await,
            Err(ServiceError::InvalidInput(_))
        ));

        // But the non-admin can be deleted.
        mgr.delete_user(other_id).await.expect("delete non-admin");
        assert_eq!(mgr.get_users().await.expect("users").len(), 1);
    }

    #[tokio::test]
    async fn providers_list_has_default_first() {
        let db = test_db().await;
        let mgr = FerrofinUserManager::new(db);
        let providers = mgr.get_authentication_providers().await.expect("providers");
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id.as_deref(), Some(DEFAULT_AUTH_PROVIDER_ID));
    }
}

#[cfg(test)]
#[path = "user_manager/account_events_tests.rs"]
mod account_events_tests;

#[cfg(test)]
#[path = "user_manager/provider_tests.rs"]
mod provider_tests;

#[cfg(test)]
#[path = "user_manager/sign_in_rules_tests.rs"]
mod sign_in_rules_tests;

#[cfg(test)]
#[path = "user_manager/password_reset_tests.rs"]
mod password_reset_tests;

#[cfg(test)]
#[path = "user_manager/row_version_tests.rs"]
mod row_version_tests;
