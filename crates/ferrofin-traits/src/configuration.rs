//! Configuration-layer traits — server configuration and display preferences.
//!
//! Port of `MediaBrowser.Controller.Configuration.IServerConfigurationManager`
//! ([`ServerConfigurationManager`]) and
//! `MediaBrowser.Controller.IDisplayPreferencesManager`
//! ([`DisplayPreferencesManager`]).
//!
//! Port rules applied throughout:
//! - `IServerConfigurationManager` extends `IConfigurationManager` (a generic
//!   `GetConfiguration<T>` / `SaveConfiguration` seam). That generic base is
//!   **not** object-safe, so it is collapsed to the two concrete accessors the
//!   server actually needs — the strongly-typed [`ServerConfiguration`] and the
//!   application paths — plus a persist call.
//! - `IDisplayPreferencesManager` returns EF entities; those become the
//!   `ferrofin-db` display-preferences rows. Identity arguments become
//!   [`uuid::Uuid`]. The C# methods are synchronous but stay `async fn ->
//!   Result` here so implementations may hit the database and surface failures
//!   uniformly.
//! - `Task`/synchronous void → `async fn -> Result<(), ServiceError>`.
//!
//! Both traits are object-safe and carry `_assert_object_safe_*` assertions.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::display_preferences::{
    DisplayPreferencesEntity, HomeSectionEntity, ItemDisplayPreferencesEntity,
};
use ferrofin_model::branding::BrandingOptions;
use ferrofin_model::configuration::{EncodingOptions, ServerConfiguration};
use uuid::Uuid;

use crate::error::ServiceError;
use crate::system::ServerApplicationPaths;

/// An immutable snapshot published after a configuration save succeeds.
#[derive(Debug, Clone)]
pub enum ConfigurationUpdate {
    /// The committed main server configuration.
    Server(Arc<ServerConfiguration>),
    /// A committed named configuration, with its normalized key and JSON body.
    Named {
        /// Case-normalized store key.
        key: String,
        /// The JSON that was committed to the store.
        json: Arc<str>,
    },
}

/// A synchronous configuration observer. Callbacks must finish promptly and
/// must not recursively save configuration. They run after persistence and
/// before the save completes, without holding the configuration's read lock.
pub type ConfigurationListener = dyn Fn(&ConfigurationUpdate) + Send + Sync;

/// An edit of the server configuration: changes the document in place and
/// answers whether to save it.
pub type ConfigurationEdit<'a> = Box<dyn FnOnce(&mut ServerConfiguration) -> bool + Send + 'a>;

/// Provides access to the server's configuration and application paths.
///
/// Port of `IServerConfigurationManager` with its generic `IConfigurationManager`
/// base collapsed to concrete accessors (see the module docs).
#[async_trait]
pub trait ServerConfigurationManager: Send + Sync {
    /// Announces a named save performed by a store outside this manager.
    ///
    /// Call only after persistence and the store's synchronous live updates
    /// succeed. Lightweight test managers without observers may ignore it.
    fn named_configuration_updated(&self, _key: &str, _json: Arc<str>) {}

    /// The resolved application paths.
    ///
    /// Returned as an `Arc<dyn>` so the paths object stays shareable and this
    /// trait remains object-safe.
    fn application_paths(&self) -> Arc<dyn ServerApplicationPaths>;

    /// The current, strongly-typed server configuration.
    ///
    /// Returned as a shared `Arc` rather than an owned value: `ServerConfiguration`
    /// is a large document (dozens of `String`s/`Vec`s plus the per-item-type
    /// metadata-options table) and this accessor sits on the per-request auth
    /// path, so handing out an owned copy cost a deep clone on every
    /// authenticated request. Readers observe fields through the handle; a
    /// caller that changes some of them goes through
    /// [`edit_configuration`](Self::edit_configuration). The handle is a
    /// point-in-time snapshot — a concurrent update swaps in a new `Arc`, so an
    /// existing handle keeps observing the document it was taken from.
    async fn configuration(&self) -> Result<Arc<ServerConfiguration>, ServiceError>;

    /// Persists a replacement server configuration (C# `ReplaceConfiguration`).
    /// The production manager keeps a stored `IsStartupWizardCompleted = true`
    /// whatever `configuration` says. It is for a caller handed the whole
    /// document: one that read it to change part of it would write back what
    /// another save changed since, so it uses
    /// [`edit_configuration`](Self::edit_configuration).
    async fn update_configuration(
        &self,
        configuration: &ServerConfiguration,
    ) -> Result<(), ServiceError>;

    /// Runs `edit` on the current configuration and saves the result when it
    /// answers `true` (C#: members assigned on the live `Configuration`, then
    /// `SaveConfiguration()`).
    ///
    /// The default implementation edits a snapshot and saves it through
    /// [`update_configuration`](Self::update_configuration), for the managers
    /// that keep no save lock; `FerrofinServerConfigurationManager` overrides
    /// it to edit the document read under its lock, so no save is undone.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] if the configuration cannot be read or saved.
    async fn edit_configuration(&self, edit: ConfigurationEdit<'_>) -> Result<(), ServiceError> {
        let mut configuration = (*self.configuration().await?).clone();
        if edit(&mut configuration) {
            self.update_configuration(&configuration).await?;
        }
        Ok(())
    }

    /// The current branding options (C# `GetConfiguration<BrandingOptions>("branding")`).
    ///
    /// Jellyfin stores this as a named configuration in a pluggable store;
    /// Ferrofin persists it alongside the main configuration. A never-configured
    /// server returns [`BrandingOptions::default`].
    async fn get_branding(&self) -> Result<BrandingOptions, ServiceError>;

    /// Persists a replacement branding configuration
    /// (C# `SaveConfiguration("branding", …)`).
    async fn update_branding(&self, branding: &BrandingOptions) -> Result<(), ServiceError>;

    /// The current ffmpeg encoding options (C# `GetEncodingOptions()`, i.e.
    /// `GetConfiguration<EncodingOptions>("encoding")`).
    ///
    /// Jellyfin stores this as a named configuration in a pluggable store;
    /// Ferrofin persists it alongside the main configuration. The default
    /// implementation returns [`EncodingOptions::default`] so the many manager
    /// impls that do not surface encoding config keep compiling; the concrete
    /// `FerrofinServerConfigurationManager` overrides it to read the persisted
    /// document. Consumed by the `FallbackFont` endpoints to resolve
    /// `FallbackFontPath`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] if the persisted configuration cannot be read or
    /// parsed.
    async fn get_encoding_options(&self) -> Result<EncodingOptions, ServiceError> {
        Ok(EncodingOptions::default())
    }

    /// The named configuration `key` (C# `GetConfiguration(key)`), as its
    /// configuration type serializes, or `None` when no store is registered
    /// under `key` (upstream's `ResourceNotFoundException`). The key is
    /// case-insensitive.
    ///
    /// Read as upstream's `LoadConfiguration` reads it: a document never saved
    /// is the type's defaults, and so is one that does not parse, which is
    /// logged with its path. The default implementation registers no store, so
    /// the lightweight managers that keep no named configurations keep
    /// compiling; `FerrofinServerConfigurationManager` overrides it.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] if the stored document exists but cannot be
    /// read. Upstream fails only on an `IOException` and serves the defaults
    /// for a permission-denied read; Ferrofin fails on both, so a save cannot
    /// replace a document nobody could see.
    async fn get_named_configuration(
        &self,
        _key: &str,
    ) -> Result<Option<serde_json::Value>, ServiceError> {
        Ok(None)
    }
}

fn _assert_object_safe_server_configuration_manager(_: &dyn ServerConfigurationManager) {}

/// Stores and retrieves per-user, per-client display preferences.
///
/// Port of `IDisplayPreferencesManager`, following upstream's implementation
/// rather than the interface's remarks, which say the getters do not save.
/// On a miss each getter stores a row of default values, as upstream's `Add` +
/// `SaveChanges` does, and returns it, so a first read writes to the database.
/// Concurrent first reads of the same user/item/client store one row and all
/// return it. The `update_*` methods save the caller's changes to a row a
/// getter returned.
#[async_trait]
pub trait DisplayPreferencesManager: Send + Sync {
    /// Gets the display preferences for a user/item/client, first storing a row
    /// of default values if none exists.
    async fn get_display_preferences(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        client: &str,
    ) -> Result<DisplayPreferencesEntity, ServiceError>;

    /// Gets the item display preferences for a user/item/client, first storing a
    /// row of default values if none exists.
    async fn get_item_display_preferences(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        client: &str,
    ) -> Result<ItemDisplayPreferencesEntity, ServiceError>;

    /// Lists the custom (key/value) display preferences for a user/item/client.
    async fn list_custom_item_display_preferences(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        client: &str,
    ) -> Result<HashMap<String, Option<String>>, ServiceError>;

    /// Replaces the custom display preferences for a user/item/client.
    async fn set_custom_item_display_preferences(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        client: &str,
        custom_preferences: &HashMap<String, Option<String>>,
    ) -> Result<(), ServiceError>;

    /// Saves the changes to an existing display-preferences row, matched by its
    /// user/item/client. It creates no row (nor does upstream's
    /// `EntityState.Modified` attach), so get the row first.
    async fn update_display_preferences(
        &self,
        display_preferences: &DisplayPreferencesEntity,
    ) -> Result<(), ServiceError>;

    /// Saves the changes to an existing item display-preferences row, matched
    /// by its `Id`. It creates no row (nor does upstream's
    /// `EntityState.Modified` attach), so get the row first.
    async fn update_item_display_preferences(
        &self,
        item_display_preferences: &ItemDisplayPreferencesEntity,
    ) -> Result<(), ServiceError>;

    /// Lists a display-preferences row's home sections, ordered by `Order`.
    ///
    /// The C# manager eager-loads these through EF's
    /// `.Include(e => e.HomeSections)`; the flat `sqlx` seam loads them
    /// explicitly instead.
    async fn list_home_sections(
        &self,
        display_preferences_id: i64,
    ) -> Result<Vec<HomeSectionEntity>, ServiceError>;

    /// Replaces a display-preferences row's home sections.
    ///
    /// Mirrors the C# `existingDisplayPreferences.HomeSections.Clear()` +
    /// re-add that `UpdateDisplayPreferences` flushes: the whole set is
    /// rewritten, never merged. Each entry is `(order, type discriminant)`.
    async fn set_home_sections(
        &self,
        display_preferences_id: i64,
        sections: &[(i32, i32)],
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe_display_preferences_manager(_: &dyn DisplayPreferencesManager) {}
