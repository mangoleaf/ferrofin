//! [`FerrofinApiKeyManager`] — the concrete [`ApiKeyManager`] over `ferrofin-db`.
//!
//! Port of the API-key surface of
//! `Jellyfin.Server.Implementations.Security.AuthenticationManager`
//! (`GetApiKeys`/`CreateApiKey`/`DeleteApiKey`). Keys live in the `ApiKeys`
//! table; each is a name plus a generated access token.
//!
//! Port rules applied:
//! - `CreateApiKey` builds a C# `ApiKey(name)`, whose constructor sets
//!   `AccessToken = Guid.NewGuid().ToString("N")` (32 lowercase hex digits, no
//!   hyphens) and `DateCreated = DateTime.UtcNow`. This port mirrors that exactly
//!   (`Uuid::new_v4().simple()`). `DateLastActivity` is never assigned, so EF
//!   stores `default(DateTime)` in that `NOT NULL` column: `0001-01-01 00:00:00`.
//! - `GetApiKeys` projects each row into an [`AuthenticationInfo`] with
//!   `AppName`/`AccessToken`/`DateCreated` from the key and empty device fields,
//!   matching the C# `Select`.
//! - `DeleteApiKey` deletes by access token; deleting an absent token is a no-op
//!   (the C# `ExecuteDeleteAsync` affects zero rows).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use ferrofin_db::Database;
use ferrofin_db::entities::security::ApiKeyEntity;
use ferrofin_db::sql;
use ferrofin_db::store::datetime_to_db;
use uuid::Uuid;

use ferrofin_model::security::AuthenticationInfo;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::security::ApiKeyManager;

use crate::auth_cache::AuthCache;
use crate::db_error::db_err;

/// The concrete API-key manager over the `ApiKeys` table.
#[derive(Clone)]
pub struct FerrofinApiKeyManager {
    db: Database,
    /// The shared token-resolution cache: a created or deleted key's token is
    /// dropped from it, so a deleted key stops authenticating at once.
    auth_cache: Arc<AuthCache>,
}

impl std::fmt::Debug for FerrofinApiKeyManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinApiKeyManager")
            .finish_non_exhaustive()
    }
}

impl FerrofinApiKeyManager {
    /// Creates an API-key manager over the given database.
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self {
            db,
            auth_cache: Arc::new(AuthCache::default()),
        }
    }

    /// Installs the shared [`AuthCache`] (composition root only) — must be the
    /// instance the authorization context reads through.
    #[must_use]
    pub fn with_auth_cache(mut self, auth_cache: Arc<AuthCache>) -> Self {
        self.auth_cache = auth_cache;
        self
    }
}

/// Projects a stored [`ApiKeyEntity`] into an [`AuthenticationInfo`].
///
/// Mirrors the C# `GetApiKeys` `Select`: the key's `Name`/`AccessToken`/
/// `DateCreated` populate `AppName`/`AccessToken`/`DateCreated`; the device
/// fields are empty strings (never `null`, matching the C# projection).
fn to_authentication_info(key: ApiKeyEntity) -> AuthenticationInfo {
    AuthenticationInfo {
        app_name: Some(key.name),
        access_token: Some(key.access_token.into()),
        date_created: key.date_created,
        device_id: Some(String::new()),
        device_name: Some(String::new()),
        app_version: Some(String::new()),
        ..Default::default()
    }
}

#[async_trait]
impl ApiKeyManager for FerrofinApiKeyManager {
    async fn get_api_keys(&self) -> Result<Vec<AuthenticationInfo>, ServiceError> {
        let keys: Vec<ApiKeyEntity> = sql::query_as(r#"SELECT * FROM "ApiKeys" ORDER BY "Id""#)
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)?;
        Ok(keys.into_iter().map(to_authentication_info).collect())
    }

    async fn create_api_key(&self, name: &str) -> Result<(), ServiceError> {
        // C# `ApiKey(name)`: token is a hyphen-free lowercase-hex GUID, created
        // now, never used (`DateLastActivity` left at `default(DateTime)`).
        let access_token = Uuid::new_v4().simple().to_string();
        sql::query(
            r#"INSERT INTO "ApiKeys" ("AccessToken", "DateCreated", "DateLastActivity", "Name")
                VALUES (?1, ?2, ?3, ?4)"#,
        )
        .bind(&access_token)
        .bind(datetime_to_db(Utc::now()))
        .bind(datetime_to_db(ferrofin_model::json::datetime::dotnet_min()))
        .bind(name)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        // A fresh random token cannot be cached yet; dropping it keeps the
        // cache's contract literal: every write of a token drops it.
        self.auth_cache.invalidate_token(&access_token);
        Ok(())
    }

    async fn delete_api_key(&self, access_token: &str) -> Result<(), ServiceError> {
        sql::query(r#"DELETE FROM "ApiKeys" WHERE "AccessToken" = ?1"#)
            .bind(access_token)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        // Revocation: the deleted key must stop authenticating NOW.
        self.auth_cache.invalidate_token(access_token);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_db;

    #[tokio::test]
    async fn create_then_list_reflects_new_key() {
        let db = test_db().await;
        let mgr = FerrofinApiKeyManager::new(db);

        mgr.create_api_key("my-cli").await.expect("create");
        let keys = mgr.get_api_keys().await.expect("list");
        assert_eq!(keys.len(), 1);
        let key = &keys[0];
        assert_eq!(key.app_name.as_deref(), Some("my-cli"));
        // Token is a 32-char hyphen-free hex GUID.
        let token = key.access_token.clone().expect("token");
        assert_eq!(token.expose().len(), 32);
        assert!(token.expose().chars().all(|c| c.is_ascii_hexdigit()));
        // Device fields are empty, not absent, per the C# projection.
        assert_eq!(key.device_id.as_deref(), Some(""));
        assert_eq!(key.device_name.as_deref(), Some(""));
        assert_eq!(key.app_version.as_deref(), Some(""));
        // The projection never assigns `DateLastActivity`: .NET's
        // `default(DateTime)`, written `0001-01-01T00:00:00.0000000Z`.
        let json = serde_json::to_value(key).expect("json");
        assert_eq!(json["DateLastActivity"], "0001-01-01T00:00:00.0000000Z");
    }

    #[tokio::test]
    async fn delete_removes_only_the_matching_key() {
        let db = test_db().await;
        let mgr = FerrofinApiKeyManager::new(db);
        mgr.create_api_key("a").await.expect("create a");
        mgr.create_api_key("b").await.expect("create b");

        let keys = mgr.get_api_keys().await.expect("list");
        assert_eq!(keys.len(), 2);
        let token_a = keys[0].access_token.clone().expect("token a");

        mgr.delete_api_key(token_a.expose()).await.expect("delete");
        let remaining = mgr.get_api_keys().await.expect("list after delete");
        assert_eq!(remaining.len(), 1);
        assert_ne!(remaining[0].access_token, Some(token_a));
    }

    #[tokio::test]
    async fn delete_absent_token_is_a_noop() {
        let db = test_db().await;
        let mgr = FerrofinApiKeyManager::new(db);
        mgr.create_api_key("a").await.expect("create");
        // Deleting a non-existent token affects zero rows and does not error.
        mgr.delete_api_key("does-not-exist").await.expect("delete");
        assert_eq!(mgr.get_api_keys().await.expect("list").len(), 1);
    }

    #[tokio::test]
    async fn tokens_are_unique_across_keys() {
        let db = test_db().await;
        let mgr = FerrofinApiKeyManager::new(db);
        mgr.create_api_key("a").await.expect("a");
        mgr.create_api_key("b").await.expect("b");
        let keys = mgr.get_api_keys().await.expect("list");
        assert_ne!(keys[0].access_token, keys[1].access_token);
    }
}
