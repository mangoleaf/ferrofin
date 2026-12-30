//! The plugin-manager seam — compiled-in (Tier 1a) and WASM (Tier 1b) plugins.
//!
//! Port of the object-safe slice of `MediaBrowser.Common.Plugins.IPluginManager`
//! that the `PluginsController` / `PackageController` API surface needs, reduced
//! to Ferrofin's model: every plugin is registered at the composition root,
//! either a Rust crate compiled into the server or a sandboxed WASM component
//! the host loaded from `{data_dir}/plugins/`. There is no .NET assembly
//! loading (see `docs/EXTENSIONS.md`). `remove_plugin` and package
//! installation are supported for WASM plugins: `install_package` downloads a
//! repository package, verifies + validates it, and stages it for the next
//! restart; compiled-in plugins reject both.
//!
//! The trait traffics only in plain data ([`PluginDescriptor`], [`PluginImage`],
//! and the `ferrofin-model` `RepositoryInfo`/`PackageInfo` wire DTOs) so it stays
//! object-safe and implementable in `ferrofin-core` without any knowledge of the
//! `ferrofin-api` router or `AppState`. The registry entries the composition
//! root builds from every plugin, [`RegisteredPlugin`] and its
//! [`PluginConfigPage`]s, are defined here too, so the plugin crates that
//! produce them need no `ferrofin-core`.

use std::path::PathBuf;

use async_trait::async_trait;
use ferrofin_model::updates::{InstallationInfo, PackageInfo, RepositoryInfo};
use uuid::Uuid;

use crate::error::ServiceError;

/// A compiled-in plugin's presentation metadata.
///
/// Stands in for the un-ported `LocalPlugin`/`PluginManifest` domain types. The
/// `ferrofin-api` layer projects this into the `PluginInfo` wire DTO (deriving the
/// `PluginStatus` from [`enabled`](Self::enabled) and
/// [`not_supported`](Self::not_supported)).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)] // independent facts of the wire entry
pub struct PluginDescriptor {
    /// The plugin's stable id.
    pub id: Uuid,
    /// The plugin's display name.
    pub name: String,
    /// The plugin's version string.
    pub version: String,
    /// A human-readable description.
    pub description: String,
    /// Whether the plugin is currently enabled.
    pub enabled: bool,
    /// Whether the plugin ships a valid image (served by `GetPluginImage`).
    pub has_image: bool,
    /// Whether the plugin can be uninstalled at runtime. Always `false` for a
    /// compiled-in Tier-1 plugin.
    pub can_uninstall: bool,
    /// The file the plugin persists its configuration into, when it names one
    /// (C# `BasePlugin.ConfigurationFileName`, e.g. `Jellyfin.Plugin.Tmdb.xml`).
    /// Reported verbatim on `GET /Plugins`; `None` omits the field, which is
    /// what upstream does for a plugin that has no configuration.
    pub configuration_file_name: Option<String>,
    /// Whether the plugin is a file this server cannot run because it was
    /// built for a plugin contract version it does not speak (upstream's
    /// `PluginStatus.NotSupported`). It is listed and can be uninstalled or
    /// updated, but nothing of it is running.
    pub not_supported: bool,
}

/// An installed plugin with a newer, installable version in the catalog.
///
/// Port of the `InstallationInfo` slice upstream's
/// `IInstallationManager.GetAvailablePluginUpdates` yields to
/// `PluginUpdateTask` — enough to name the package and the version to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginUpdateInfo {
    /// The plugin's stable id (the catalog package's guid).
    pub id: Uuid,
    /// The package name, as the repository advertises it.
    pub name: String,
    /// The version currently installed.
    pub installed_version: String,
    /// The newer compatible version available for install.
    pub version: String,
    /// The repository that offers [`version`](Self::version), so the install
    /// resolves the same catalog entry this update was chosen from (upstream's
    /// `InstallationInfo` pins the `SourceUrl` for the same reason). `None`
    /// leaves the repository unconstrained.
    pub repository_url: Option<String>,
}

/// A plugin's image, served by `GET /Plugins/{id}/{version}/Image`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginImage {
    /// The image's MIME type (e.g. `image/png`).
    pub content_type: String,
    /// Where the image is, which decides how it is served.
    pub source: PluginImageSource,
}

/// Where a [`PluginImage`] is: `GetPluginImage`'s two branches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginImageSource {
    /// Bytes the plugin carries (the `ImageResourceName` branch's
    /// `File(stream, …)`).
    Bytes(Vec<u8>),
    /// The file stored for a repository plugin (the `ImagePath` branch's
    /// `PhysicalFile`): served with the file's `Last-Modified`, answering a
    /// conditional request.
    File(PathBuf),
}

/// A compiled-in plugin registered with the manager at the composition root.
///
/// Plain data only (no `ferrofin-api`/router types) so the manager stays below the
/// dependency arrow; the composition root maps its richer `FerrofinPlugin` trait
/// objects down to these entries.
#[derive(Debug, Clone)]
pub struct RegisteredPlugin {
    /// The plugin's presentation metadata.
    pub descriptor: PluginDescriptor,
    /// The plugin's bundled image, if any.
    pub image: Option<PluginImage>,
    /// The plugin's default configuration (JSON bytes), returned until the admin
    /// writes a value.
    pub default_config: Vec<u8>,
    /// The plugin's dashboard pages/resources — projected into
    /// `GET /web/ConfigurationPages` + served by
    /// `GET /web/ConfigurationPage?name=…` so the dashboard shows a Settings
    /// link. The first page is the plugin's main settings page (jellyfin-web
    /// links the first page whose `PluginId` matches); the rest are typically
    /// the JS/CSS resources that page loads by name.
    pub config_pages: Vec<PluginConfigPage>,
    /// The file a runtime-loaded (WASM) plugin was loaded from, whatever its
    /// name; uninstalling the plugin deletes it. `None` for a compiled-in one.
    pub artifact: Option<PathBuf>,
    /// Changes every read of the plugin's configuration, not what is stored:
    /// adds the members its configuration type computes from its others (C#
    /// get-only properties, which `GET /Plugins/{id}/Configuration` serializes
    /// and a save ignores), or replaces in memory what the plugin's constructor
    /// replaces (a stored default the plugin has since changed).
    pub config_view: Option<fn(&mut serde_json::Map<String, serde_json::Value>)>,
    /// Removes what the plugin's configuration must never hold from a document
    /// posted to `POST /Plugins/{id}/Configuration`, before it is stored.
    pub config_save: Option<fn(&mut serde_json::Map<String, serde_json::Value>)>,
}

/// One dashboard page (or page resource) a plugin ships. Mirrors the C#
/// `PluginPageInfo`: a name the dashboard fetches by, the bytes, and whether the
/// page gets a main-menu (drawer) link.
#[derive(Debug, Clone)]
pub struct PluginConfigPage {
    /// The name the page is fetched by (`?name=…`); resources keep their file
    /// extension (e.g. `introskipper.js`) so the server picks the MIME type.
    pub name: String,
    /// The raw page/resource bytes.
    pub bytes: Vec<u8>,
    /// Whether the dashboard drawer shows a direct link to this page
    /// (`EnableInMainMenu`).
    pub enable_in_main_menu: bool,
    /// The MIME type the page is served with, where its name's extension does
    /// not give it (upstream takes it from the embedded resource's file name).
    pub content_type: Option<&'static str>,
    /// The label of the page's dashboard link (`PluginPageInfo.DisplayName`);
    /// `None` or blank labels it with the plugin's name.
    pub display_name: Option<String>,
    /// The Material icon of the page's dashboard link
    /// (`PluginPageInfo.MenuIcon`); `None` leaves jellyfin-web's default.
    pub menu_icon: Option<String>,
}

impl RegisteredPlugin {
    /// Builds a registration, normalizing `has_image`/`can_uninstall` on the
    /// descriptor. Image presence drives `has_image`.
    ///
    /// `can_uninstall` is forced **`true`** even though a compiled-in extension
    /// can't actually be removed at runtime. jellyfin-web gates the dashboard
    /// enable/disable toggle on `CanUninstall` — the *same* flag as the uninstall
    /// button, with no separate "can be disabled" field — so reporting `false`
    /// hides the toggle entirely and the extension is stuck showing "Active".
    /// We report `true` to surface the toggle;
    /// [`remove_plugin`](PluginManager::remove_plugin) still honestly rejects
    /// the uninstall itself.
    #[must_use]
    pub fn new(mut descriptor: PluginDescriptor, image: Option<PluginImage>) -> Self {
        descriptor.has_image = image.is_some();
        descriptor.can_uninstall = true;
        Self {
            descriptor,
            image,
            default_config: b"{}".to_vec(),
            config_pages: Vec::new(),
            artifact: None,
            config_view: None,
            config_save: None,
        }
    }

    /// Records the file a runtime-loaded plugin came from (see
    /// [`Self::artifact`]).
    #[must_use]
    pub fn with_artifact(mut self, path: PathBuf) -> Self {
        self.artifact = Some(path);
        self
    }

    /// Reports `CanUninstall: false`, undoing the `true` [`Self::new`] forces.
    ///
    /// That `true` exists to surface jellyfin-web's enable/disable toggle for a
    /// compiled-in **extension**. Jellyfin's own in-tree provider plugins
    /// (TMDb, OMDb, MusicBrainz, AudioDB, Studio Images) report `false`, and
    /// they are the row `GET /Plugins` is diffed against, so they opt back out.
    #[must_use]
    pub fn non_removable(mut self) -> Self {
        self.descriptor.can_uninstall = false;
        self
    }

    /// Sets the plugin's default configuration JSON.
    #[must_use]
    pub fn with_default_config(mut self, config: Vec<u8>) -> Self {
        self.default_config = config;
        self
    }

    /// Sets [`Self::config_view`].
    #[must_use]
    pub fn with_config_view(
        mut self,
        view: fn(&mut serde_json::Map<String, serde_json::Value>),
    ) -> Self {
        self.config_view = Some(view);
        self
    }

    /// Sets [`Self::config_save`].
    #[must_use]
    pub fn with_config_save(
        mut self,
        save: fn(&mut serde_json::Map<String, serde_json::Value>),
    ) -> Self {
        self.config_save = Some(save);
        self
    }

    /// Appends a dashboard page/resource. Call once per page; the first call
    /// registers the plugin's main settings page.
    #[must_use]
    pub fn with_config_page(mut self, page: PluginConfigPage) -> Self {
        self.config_pages.push(page);
        self
    }
}

/// A write to a plugin's files in progress
/// ([`PluginManager::hold_plugin_files`]); it ends when this drops. Not
/// `Send`, so an `async` caller cannot keep it across an `.await`.
#[derive(Debug, Default)]
#[must_use = "the write is protected only while this lives"]
pub struct PluginFilesHold<'a>(pub Option<std::sync::RwLockReadGuard<'a, ()>>);

/// Manages the server's compiled-in plugins and package repositories.
///
/// Port of `IPluginManager` (the Tier-1 slice). Every method but the in-memory
/// [`completed_installations`](Self::completed_installations) is `async fn ->
/// Result<_, ServiceError>`; `Guid` → [`Uuid`]. Plugin *configuration* is opaque
/// JSON bytes (the wire `BasePluginConfiguration` is an open object each plugin
/// subclasses), stored per plugin.
#[async_trait]
pub trait PluginManager: Send + Sync {
    /// Lists all installed (compiled-in) plugins.
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError>;

    /// Gets a single plugin by id, if installed.
    async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError>;

    /// Enables the plugin with the given id (persisted across restarts).
    async fn enable_plugin(&self, id: Uuid) -> Result<(), ServiceError>;

    /// Disables the plugin with the given id (persisted across restarts).
    async fn disable_plugin(&self, id: Uuid) -> Result<(), ServiceError>;

    /// Whether `GET /Plugins` reports the plugin as `Restart`: an enable
    /// turned it on since the start. In memory only, as upstream's
    /// `LocalPlugin.RestartRequired`. The default reports none.
    fn restart_required(&self, _id: Uuid) -> bool {
        false
    }

    /// Removes the plugin with the given id.
    ///
    /// Tier-1 plugins are compiled in and cannot be removed at runtime; the real
    /// manager rejects with [`ServiceError::InvalidInput`].
    async fn remove_plugin(&self, id: Uuid) -> Result<(), ServiceError>;

    /// Taken for one write to a file of plugin `id`: its segment cache, its
    /// key/value state, its own directory. `None` once the plugin was
    /// uninstalled since the boot, and then the write must not happen. The
    /// uninstall waits for the holds already taken before it deletes the
    /// files, so no write puts one back.
    ///
    /// Hold it over the file write alone, never over a guest call: every
    /// uninstall waits for it. A thread holding one must not take another. The
    /// default never refuses, for a manager that uninstalls nothing.
    fn hold_plugin_files(&self, _id: Uuid) -> Option<PluginFilesHold<'_>> {
        Some(PluginFilesHold::default())
    }

    /// Returns a plugin's stored configuration as JSON bytes (`{}` when unset).
    ///
    /// [`ServiceError::NotFound`] when no such plugin is installed.
    async fn get_plugin_configuration(&self, id: Uuid) -> Result<Vec<u8>, ServiceError>;

    /// Persists a plugin's configuration (opaque JSON bytes).
    ///
    /// [`ServiceError::NotFound`] when no such plugin is installed;
    /// [`ServiceError::InvalidInput`] when `config` is not valid JSON.
    async fn set_plugin_configuration(&self, id: Uuid, config: Vec<u8>)
    -> Result<(), ServiceError>;

    /// A plugin's private data (opaque bytes, JSON by convention), or `None`
    /// while it has none.
    ///
    /// Kept beside the plugin's configuration in a file no route serves:
    /// [`get_plugin_configuration`](Self::get_plugin_configuration) never
    /// returns it, and `POST /Plugins/{id}/Configuration` cannot write it. It
    /// is for what a plugin must keep but no administrator may read back, such
    /// as the Single Sign-On plugin's client secrets. The default reports
    /// none, for a manager that keeps no files.
    ///
    /// # Errors
    /// [`ServiceError::NotFound`] when no such plugin is installed; backend
    /// errors when the file cannot be read.
    async fn get_plugin_private_data(&self, _id: Uuid) -> Result<Option<Vec<u8>>, ServiceError> {
        Ok(None)
    }

    /// Replaces a plugin's private data (see
    /// [`get_plugin_private_data`](Self::get_plugin_private_data)), written
    /// whole (a temporary file, then a rename) and readable by the server's
    /// user only (`0600` on Unix). The default refuses, for a manager that
    /// keeps no files.
    ///
    /// # Errors
    /// [`ServiceError::NotFound`] when no such plugin is installed; backend
    /// errors when the file cannot be written.
    async fn set_plugin_private_data(&self, _id: Uuid, _data: Vec<u8>) -> Result<(), ServiceError> {
        Err(ServiceError::backend(
            "this plugin manager keeps no private plugin data",
        ))
    }

    /// Returns a plugin's bundled image, or `None` when it has none.
    async fn plugin_image(&self, id: Uuid) -> Result<Option<PluginImage>, ServiceError>;

    /// Lists the configured package repositories.
    async fn get_repositories(&self) -> Result<Vec<RepositoryInfo>, ServiceError>;

    /// Replaces the configured package repositories (persisted).
    async fn set_repositories(&self, repositories: Vec<RepositoryInfo>)
    -> Result<(), ServiceError>;

    /// Lists the packages available from the enabled repositories.
    ///
    /// Port of `IInstallationManager.GetAvailablePackages`: each enabled
    /// repository's manifest, with `repositoryName`/`repositoryUrl` stamped from
    /// the repository actually fetched, versions built against a newer
    /// `targetAbi` removed, packages left with no compatible version dropped, and
    /// same-identity packages from different repositories merged into one entry.
    ///
    /// This is the *installable* catalogue and nothing else — upstream's
    /// `PackageController.GetPackages` returns exactly this. Installed plugins
    /// are `/Plugins`; a compiled-in extension is resolvable through
    /// [`find_package`](Self::find_package) but is not listed here.
    async fn list_packages(&self) -> Result<Vec<PackageInfo>, ServiceError>;

    /// Resolves one package by name and/or assembly guid — what
    /// `GET /Packages/{name}` serves.
    ///
    /// Port of `InstallationManager.FilterPackages`, whose two predicates are
    /// **alternatives**:
    ///
    /// ```text
    /// if (!id.IsEmpty())          … Where(x => x.Id.Equals(id));
    /// else if (name is not null)  … Where(x => x.Name.Equals(name, OrdinalIgnoreCase));
    /// ```
    ///
    /// So a non-empty guid selects on its own and the name is ignored; an
    /// all-zeros guid is `IsEmpty()` and falls through to the name branch. A
    /// plugin bundled with the server (`CanUninstall: false`) resolves to
    /// `None` before any repository is fetched (`PackageController.IsBundledPlugin`).
    ///
    /// # Errors
    /// Backend errors from reading the catalogue.
    async fn find_package(
        &self,
        name: Option<&str>,
        assembly_guid: Option<Uuid>,
    ) -> Result<Option<PackageInfo>, ServiceError> {
        let catalog = self.list_packages().await?;
        if let Some(id) = assembly_guid.filter(|g| !g.is_nil()) {
            return Ok(catalog.into_iter().find(|p| p.id == id));
        }
        let Some(name) = name else { return Ok(None) };
        Ok(catalog
            .into_iter()
            .find(|p| ferrofin_util::string_extensions::equals_ordinal_ignore_case(&p.name, name)))
    }

    /// The installed plugins for which a newer, installable version exists in
    /// the configured repositories.
    ///
    /// Port of `IInstallationManager.GetAvailablePluginUpdates`, which backs
    /// upstream's `PluginUpdateTask`: every enabled installed plugin is looked
    /// up in the catalog and offered its newest compatible version above the
    /// one installed. The default implementation reports none (a manager
    /// without an installer has nothing to update).
    ///
    /// # Errors
    /// Backend errors from reading the configured repositories.
    async fn available_plugin_updates(&self) -> Result<Vec<PluginUpdateInfo>, ServiceError> {
        Ok(Vec::new())
    }

    /// Installs a package from the configured repositories: resolve →
    /// download → verify checksum → validate the artifact → stage into the
    /// WASM plugins directory. The plugin activates on the next restart
    /// (the implementation marks restart-required).
    ///
    /// `assembly_guid` wins over `name` when present (names collide across
    /// repositories); `repository_url` filters candidate versions; `version`
    /// pins one, else the newest is chosen.
    ///
    /// # Errors
    /// [`ServiceError::NotFound`] for an unknown package/version, or a plugin
    /// bundled with the server (`CanUninstall: false`), before any fetch;
    /// [`ServiceError::InvalidInput`] for checksum/ABI/validation failures;
    /// backend errors for download or filesystem problems;
    /// [`ServiceError::Cancelled`] when
    /// [`cancel_installation`](Self::cancel_installation) stopped it, with
    /// nothing staged. The default implementation rejects (a manager without
    /// an installer).
    async fn install_package(
        &self,
        _name: &str,
        _assembly_guid: Option<Uuid>,
        _version: Option<&str>,
        _repository_url: Option<&str>,
    ) -> Result<(), ServiceError> {
        Err(ServiceError::invalid_input(
            "runtime plugin installation is not available on this server",
        ))
    }

    /// Cancels the running [`install_package`](Self::install_package) of the
    /// package `package_id`. With none running, or once its artifact is being
    /// staged, it does nothing.
    ///
    /// Port of `IInstallationManager.CancelInstallation`, without the `bool`
    /// its only caller ignores.
    fn cancel_installation(&self, _package_id: Uuid) {}

    /// Every package [`install_package`](Self::install_package) installed or
    /// updated since the server started, in install order.
    ///
    /// Port of `IInstallationManager.CompletedInstallations`, which
    /// `SystemManager.GetSystemInfo` reports. In memory only, as upstream's: the
    /// restart that activates the plugins starts it empty again. The default
    /// implementation reports none (a manager without an installer).
    fn completed_installations(&self) -> Vec<InstallationInfo> {
        Vec::new()
    }

    /// The plugin configuration pages — the dashboard `GET /web/ConfigurationPages`
    /// list, projected from plugins that ship a settings page. Defaults to empty
    /// (a plugin without a page has no dashboard settings link).
    async fn get_configuration_pages(
        &self,
    ) -> Result<Vec<ferrofin_model::plugins::ConfigurationPageInfo>, ServiceError> {
        Ok(Vec::new())
    }

    /// A configuration page by its page `name`, for
    /// `GET /web/ConfigurationPage`. Defaults to `None` (no such page).
    async fn get_configuration_page(
        &self,
        _name: &str,
    ) -> Result<Option<PluginConfigPage>, ServiceError> {
        Ok(None)
    }
}

fn _assert_object_safe_plugin_manager(_: &dyn PluginManager) {}

/// Validates a downloaded plugin artifact before it is committed to disk.
///
/// Implemented by the WASM host crate (which owns wasmtime and the plugin
/// ABI); injected into the plugin manager at the composition root. This seam
/// exists because `ferrofin-core` must not depend on `ferrofin-wasm` (the
/// dependency arrow points the other way).
#[async_trait]
pub trait PluginArtifactValidator: Send + Sync {
    /// The plugin ABIs this server supports (e.g. `ferrofin:plugin@0.6.0`),
    /// newest first: a manifest version's `targetAbi` must be one of them.
    fn supported_abis(&self) -> &[&str];

    /// Checks that `bytes` is a loadable component of a supported world
    /// and returns its self-reported identity + declared egress. Runs in a
    /// throwaway sandbox with the standard limits and no capabilities armed
    /// — the artifact cannot reach the network or the library during
    /// validation.
    ///
    /// # Errors
    /// [`ServiceError::InvalidInput`] describing why the artifact is not a
    /// valid plugin (not a component, wrong world, bad descriptor, …).
    async fn validate(&self, bytes: &[u8]) -> Result<ValidatedArtifact, ServiceError>;
}

/// What install-time validation learns about an artifact.
#[derive(Debug, Clone)]
pub struct ValidatedArtifact {
    /// The plugin's self-reported descriptor id.
    pub id: Uuid,
    /// The plugin's declared public-egress allowlist, verbatim — recorded
    /// at install so an upgrade that GROWS a plugin's reach is loudly
    /// visible in the server log.
    pub declared_egress: Vec<String>,
    /// The kinds of access the plugin has, by the names the plugin contract
    /// gives them: declared, or worked out from what a plugin built before
    /// plugins declared them uses.
    pub access: Vec<String>,
}

fn _assert_object_safe_plugin_artifact_validator(_: &dyn PluginArtifactValidator) {}

/// Which library items the "Plugin media analysis" pass has offered to which
/// analyzer plugin: the Ferrofin-owned `FerrofinPluginOfferedItems` table
/// (migration 0049). Jellyfin has no plugin analysis pass, so this is
/// Ferrofin's own.
///
/// The pass writes it here and reads it back through
/// [`InternalItemsQuery::not_offered_to_plugin`](crate::options::InternalItemsQuery::not_offered_to_plugin),
/// an anti-join in the item query. A row goes with its item: deleting the
/// item deletes its rows.
#[async_trait]
pub trait PluginOfferedItemStore: Send + Sync {
    /// Records that `plugin_id` has been offered `item_ids`, now. An item
    /// already recorded keeps its first time, and an id no longer in the
    /// library is skipped.
    ///
    /// # Errors
    /// When the database fails.
    async fn mark_offered(&self, plugin_id: Uuid, item_ids: &[Uuid]) -> Result<(), ServiceError>;

    /// Records as offered to `plugin_id`, now, every item of `kinds` created
    /// before `created_before` (and at or after `created_from`, when given),
    /// and every undated one too when `include_undated`, except the items in
    /// `except`. Returns how many items it recorded that were not recorded
    /// already.
    ///
    /// This is the switch from the pass's old `DateCreated` watermark: the
    /// items it had offered by that rule count as offered.
    ///
    /// # Errors
    /// When the database fails.
    async fn mark_offered_created_between(
        &self,
        plugin_id: Uuid,
        kinds: &[ferrofin_model::data::BaseItemKind],
        created_from: Option<chrono::DateTime<chrono::Utc>>,
        created_before: chrono::DateTime<chrono::Utc>,
        include_undated: bool,
        except: &[Uuid],
    ) -> Result<u64, ServiceError>;

    /// Forgets every item offered to `plugin_id`, so the plugin installed
    /// again is offered the whole library, as it was the first time.
    ///
    /// # Errors
    /// When the database fails.
    async fn forget_plugin(&self, plugin_id: Uuid) -> Result<(), ServiceError>;
}

fn _assert_object_safe_plugin_offered_item_store(_: &dyn PluginOfferedItemStore) {}

/// One step of a web-file transformation pipeline.
///
/// Port of the File Transformation plugin's `TransformFile` delegate: given the
/// served file's (web-root-relative) path and its current textual contents,
/// returns the transformed contents, or `None` for no change. Implementations
/// must be pure over their inputs plus their own configuration — the pipeline
/// may run them on every request of a matching file.
#[async_trait]
pub trait FileTransformer: Send + Sync {
    /// Transforms `contents` for the file at `path`: the new contents, or
    /// `None` to leave them unchanged. The contents are borrowed so that the
    /// pipeline keeps them, without a copy, for a result it refuses (one past
    /// its output cap).
    async fn transform(&self, path: &str, contents: &str) -> Option<String>;

    /// Whether [`transform`](Self::transform) could change the file at `path`
    /// now. `false` promises that it would return the contents unchanged; a
    /// file whose matching steps all answer `false` is served as it is on
    /// disk, without the pipeline. `true` is always safe, and the default.
    async fn would_transform(&self, _path: &str) -> bool {
        true
    }
}

fn _assert_object_safe_file_transformer(_: &dyn FileTransformer) {}

/// One HTTP request routed into a plugin's own URL space
/// (`/Plugins/{id}/web/…`), with the caller's identity already resolved —
/// a plugin never sees credentials or tokens.
#[derive(Debug, Clone)]
pub struct PluginWebRequest {
    /// The HTTP method (`GET`, `POST`, …).
    pub method: String,
    /// The path RELATIVE to the plugin's prefix, leading `/` included.
    pub path: String,
    /// The raw query string (`""` when absent).
    pub query: String,
    /// Request headers as (name, value) pairs.
    pub headers: Vec<(String, String)>,
    /// The request body (the transport layer caps its size).
    pub body: Option<Vec<u8>>,
    /// The authenticated caller's user id, when there is one.
    pub user_id: Option<uuid::Uuid>,
    /// Whether the caller is an administrator (or an API key).
    pub is_admin: bool,
    /// Whether the caller presented valid credentials at all.
    pub is_authenticated: bool,
}

/// A plugin's response to a [`PluginWebRequest`].
#[derive(Debug, Clone)]
pub struct PluginWebResponse {
    /// The HTTP status code.
    pub status: u16,
    /// Response headers as (name, value) pairs.
    pub headers: Vec<(String, String)>,
    /// The response body bytes.
    pub body: Vec<u8>,
}

/// Dispatches requests from the per-plugin URL space to the plugin that
/// owns it. Implemented by the WASM host (the API layer depends only on
/// this seam); absent or unknown/disabled plugin ⇒ the route 404s.
#[async_trait]
pub trait PluginRequestHandler: Send + Sync {
    /// Handles one request for `plugin_id`. `Ok(None)` means "no such
    /// plugin (or it is disabled)" — the transport turns that into `404`.
    ///
    /// # Errors
    /// [`ServiceError::Unavailable`] when the plugin has no room for the
    /// request right now (the transport answers `503`); backend failures (the
    /// plugin trapping, the runtime being gone).
    async fn handle(
        &self,
        plugin_id: uuid::Uuid,
        request: PluginWebRequest,
    ) -> Result<Option<PluginWebResponse>, ServiceError>;
}

/// Object-safety guard.
fn _assert_plugin_request_handler_object_safe(_: &dyn PluginRequestHandler) {}

/// The web-file transformation pipeline — the File Transformation plugin's
/// `IWebFileTransformation{Read,Write}Service`, as one object-safe seam.
///
/// Registrations map a file-name pattern (an exact web-root-relative path, or a
/// regex) to an ordered pipeline of [`FileTransformer`]s. The static web server
/// consults [`needs_transformation`](Self::needs_transformation) per request and
/// routes matching files through [`run_transformation`](Self::run_transformation).
#[async_trait]
pub trait FileTransformationService: Send + Sync {
    /// Whether any registered transformation matches `path` (leading `/`
    /// ignored). Port of `NeedsTransformation`.
    async fn needs_transformation(&self, path: &str) -> bool;

    /// Whether running the pipeline could change `path` now, for a path
    /// [`needs_transformation`](Self::needs_transformation) matched: some
    /// matching step would ([`FileTransformer::would_transform`]). While none
    /// would, the static server sends the file as it is on disk, still
    /// revalidated on every load. The default, `true`, always runs it.
    async fn would_transform(&self, _path: &str) -> bool {
        true
    }

    /// Runs the matching pipeline over `contents`, returning the transformed
    /// text (unchanged when nothing matches). Port of `RunTransformation`.
    async fn run_transformation(&self, path: &str, contents: String) -> String;

    /// Registers an in-process transformer for `file_name_pattern` under `id`
    /// (idempotent per id within a pattern). Port of `AddTransformation`.
    async fn add_transformation(
        &self,
        id: Uuid,
        file_name_pattern: &str,
        transformer: std::sync::Arc<dyn FileTransformer>,
    );

    /// Registers an HTTP-callback transformer: the pipeline POSTs
    /// `{"contents": …}` to `endpoint` (a relative endpoint resolves against
    /// this server's own base URL) and uses the response body as the
    /// transformed contents. Port of the `TransformationEndpoint` callback in
    /// `TransformationHelper.ApplyTransformation`.
    async fn add_endpoint_transformation(&self, id: Uuid, file_name_pattern: &str, endpoint: &str);

    /// Removes every registration made under `id`. Port of `RemoveTransformation`.
    async fn remove_transformation(&self, id: Uuid);
}

fn _assert_object_safe_file_transformation_service(_: &dyn FileTransformationService) {}

/// A disabled [`PluginManager`]: no plugins installed, no repositories, mutators
/// rejected. Used as the [`AppState`](../../ferrofin_api/state) default so test
/// constructors compile; the composition root injects the real manager.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisabledPluginManager;

impl DisabledPluginManager {
    /// The shared "no such plugin" error for id-addressed methods.
    fn not_found(id: Uuid) -> ServiceError {
        ServiceError::not_found(format!("plugin {id}"))
    }
}

#[async_trait]
impl PluginManager for DisabledPluginManager {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, _id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok(None)
    }
    async fn enable_plugin(&self, id: Uuid) -> Result<(), ServiceError> {
        Err(Self::not_found(id))
    }
    async fn disable_plugin(&self, id: Uuid) -> Result<(), ServiceError> {
        Err(Self::not_found(id))
    }
    async fn remove_plugin(&self, id: Uuid) -> Result<(), ServiceError> {
        Err(Self::not_found(id))
    }
    async fn get_plugin_configuration(&self, id: Uuid) -> Result<Vec<u8>, ServiceError> {
        Err(Self::not_found(id))
    }
    async fn set_plugin_configuration(
        &self,
        id: Uuid,
        _config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        Err(Self::not_found(id))
    }
    async fn get_plugin_private_data(&self, id: Uuid) -> Result<Option<Vec<u8>>, ServiceError> {
        Err(Self::not_found(id))
    }
    async fn set_plugin_private_data(&self, id: Uuid, _data: Vec<u8>) -> Result<(), ServiceError> {
        Err(Self::not_found(id))
    }
    async fn plugin_image(&self, _id: Uuid) -> Result<Option<PluginImage>, ServiceError> {
        Ok(None)
    }
    async fn get_repositories(&self) -> Result<Vec<RepositoryInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn set_repositories(
        &self,
        _repositories: Vec<RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        Err(ServiceError::backend("plugin subsystem is not configured"))
    }
    async fn list_packages(&self) -> Result<Vec<PackageInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::{DisabledPluginManager, PluginDescriptor, PluginManager};
    use uuid::Uuid;

    #[test]
    fn descriptor_default_is_empty_and_disabled() {
        let d = PluginDescriptor::default();
        assert_eq!(d.name, "");
        assert!(!d.enabled);
        assert!(!d.can_uninstall);
        assert!(d.id.is_nil());
    }

    #[tokio::test]
    async fn disabled_manager_has_no_plugins() {
        let mgr = DisabledPluginManager;
        let plugins = mgr.list_plugins().await.expect("list");
        assert!(plugins.is_empty(), "{plugins:?}");
        assert!(mgr.get_plugin(Uuid::new_v4()).await.expect("get").is_none());
        let repositories = mgr.get_repositories().await.expect("repos");
        assert!(repositories.is_empty(), "{repositories:?}");
        let packages = mgr.list_packages().await.expect("pkgs");
        assert!(packages.is_empty(), "{packages:?}");
        assert!(mgr.enable_plugin(Uuid::new_v4()).await.is_err());
        assert!(mgr.set_repositories(Vec::new()).await.is_err());
    }
}
