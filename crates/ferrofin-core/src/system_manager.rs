//! [`FerrofinSystemManager`] — the concrete `SystemManager`.
//!
//! Port of `Emby.Server.Implementations.SystemManager`. Assembles the
//! [`SystemInfo`]/[`PublicSystemInfo`] responses, reports storage usage, and
//! drives the restart/shutdown lifecycle.
//!
//! Collaborators, and how the C# constructor arguments map here:
//! - `IServerApplicationHost` → the injected [`ServerApplicationHost`]
//!   (`Version`, friendly name, ports, smart API URL, pending-restart flag).
//! - `IServerConfigurationManager` → the injected [`ServerConfigurationManager`]
//!   (startup-wizard flag, cast-receiver apps, transcode temp path).
//! - `IServerApplicationPaths` → the concrete
//!   [`FerrofinServerApplicationPaths`]
//!   (program-data/web/log/cache/metadata folders for storage info).
//! - `IHostApplicationLifetime` → the injected [`LifecycleController`] seam
//!   (`StopApplication`, restart flag). Not a ferrofin-traits trait — the C#
//!   equivalent is ASP.NET Core hosting — so it is defined here.
//! - `IInstallationManager` (completed installations) → the injected
//!   [`PluginManager`], which installs packages here
//!   ([`with_installation_manager`](FerrofinSystemManager::with_installation_manager)).
//! - `IStartupOptions` (package name), plus the host facts that are *not* on the
//!   [`ServerApplicationHost`] trait (server version string, system id, product
//!   name), are supplied as a plain [`SystemHostFacts`] value — the composition
//!   root fills them.
//! - Storage free-space and the per-library folders come through the
//!   [`StorageProbe`] and [`LibraryStorageProvider`] seams so the manager can be
//!   tested without real disks or a library manager (which is out of this unit's
//!   scope). Defaults probe the real filesystem and report no libraries.
//!
//! Restart/shutdown are best-effort fire-and-forget in C# (`Task.Run` after a
//! 100 ms delay); here they call `stop` with the restart decision
//! (`ShouldRestart`), returning once the request is issued.

use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_model::system::{
    FolderStorageInfo, LibraryStorageInfo, PublicSystemInfo, SystemInfo, SystemStorageInfo,
};
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::net::RequestContext;
use ferrofin_traits::plugins::{DisabledPluginManager, PluginManager};
use ferrofin_traits::system::{ServerApplicationHost, ServerApplicationPaths};

use crate::app_paths::FerrofinServerApplicationPaths;

/// Static host facts not exposed by the [`ServerApplicationHost`] trait.
///
/// Filled by the composition root. Mirrors the C# `IServerApplicationHost`
/// `ApplicationVersionString`/`SystemId`/`Name` and `IStartupOptions.PackageName`.
#[derive(Debug, Clone, Default)]
pub struct SystemHostFacts {
    /// The server version string (`ApplicationVersionString`).
    pub version: Option<String>,
    /// The product name (`Name`).
    pub product_name: Option<String>,
    /// The stable server id (`SystemId`).
    pub system_id: Option<String>,
    /// The package name (`IStartupOptions.PackageName`).
    pub package_name: Option<String>,
    /// The transcoding temp path override (`EncodingOptions.TranscodingTempPath`,
    /// owned by the encoding layer); `None` falls back to `{cache}/transcodes`.
    pub transcoding_temp_path: Option<String>,
}

/// Drives application restart/shutdown.
///
/// Port of the slice of `IHostApplicationLifetime`/`IServerApplicationHost` the
/// system manager uses. `restart` calls `stop(true)`, which records the restart
/// decision (`ShouldRestart`); `shutdown` calls `stop(false)`. Neither raises
/// `HasPendingRestart`.
#[async_trait]
pub trait LifecycleController: Send + Sync {
    /// Requests application stop, restarting afterwards when `restart` is set,
    /// and marks the application shutting down. Leaves
    /// [`has_pending_restart`](Self::has_pending_restart) as it was
    /// (`ShutdownInternal` sets only `ShouldRestart`).
    async fn stop(&self, restart: bool) -> Result<(), ServiceError>;

    /// Whether a restart is currently pending (`HasPendingRestart`).
    fn has_pending_restart(&self) -> bool;

    /// Flags that a restart is required WITHOUT stopping (e.g. a plugin was
    /// installed/uninstalled and activates on the next restart). Surfaces as
    /// `SystemInfo.HasPendingRestart` until the restart happens.
    fn mark_restart_required(&self);

    /// Whether the application is currently shutting down.
    fn is_shutting_down(&self) -> bool;
}

/// Probes a folder's storage usage.
///
/// A seam over the OS free-/used-space query (C# `StorageHelper.GetFreeSpaceOf`)
/// so storage-info assembly is testable. The default [`FsStorageProbe`] queries
/// the real filesystem: `statvfs` on unix, `GetDiskFreeSpaceExW` on Windows.
pub trait StorageProbe: Send + Sync {
    /// Returns the storage info for `path` (resolved path, free/used bytes).
    fn probe(&self, path: &str) -> FolderStorageInfo;

    /// Probes several paths in one pass.
    ///
    /// `GET /System/Info/Storage` reports seven fixed folders plus every library
    /// location, so the real probe reads the mount table once here rather than
    /// once per folder. The default implementation fans out to
    /// [`probe`](StorageProbe::probe).
    fn probe_all(&self, paths: &[String]) -> Vec<FolderStorageInfo> {
        paths.iter().map(|p| self.probe(p)).collect()
    }

    /// The storage info the boot and restore floor judges
    /// (`StorageHelper.TestDataDirectorySize`'s `new DriveInfo(path)`): on
    /// Unix, the byte counts of the folder's own filesystem, which a
    /// per-directory quota can make smaller than its drive's. The default
    /// implementation is [`probe`](StorageProbe::probe).
    fn probe_folder(&self, path: &str) -> FolderStorageInfo {
        self.probe(path)
    }
}

/// The default storage probe: reports the path with the free/used bytes and the
/// drive type of the filesystem it lives on.
///
/// Port of `StorageHelper.GetFreeSpaceOf`
/// (`Jellyfin.Server.Implementations/StorageHelpers/StorageHelper.cs`):
///
/// ```text
/// try {
///     var resolvedPath = ResolvePath(path);
///     DriveInfo? bestMatch = /* the deepest of DriveInfo.GetDrives() containing resolvedPath */;
///     if (bestMatch is null) throw new InvalidOperationException(...);
///     FreeSpace   = bestMatch.AvailableFreeSpace;
///     UsedSpace   = bestMatch.TotalSize - bestMatch.AvailableFreeSpace;
///     StorageType = bestMatch.DriveType.ToString();
///     DeviceId    = bestMatch.Name;
/// } catch {
///     FreeSpace = -1; UsedSpace = -1; StorageType = null; DeviceId = null;
/// }
/// ```
///
/// `DeviceId` is the mount point or drive root (`C:\`) of the filesystem
/// holding the folder, so folders that share a disk show the same one. There
/// is deliberately **no** walk up to the nearest existing ancestor: in C# a
/// path that does not exist makes `ResolvePath` throw and the catch arm reports
/// `-1`. The byte counts of [`probe`](StorageProbe::probe) and
/// [`probe_all`](StorageProbe::probe_all) are that drive's, as upstream's; the
/// boot and restore floor reads the folder's own instead, through
/// [`probe_folder`](StorageProbe::probe_folder). One deliberate difference: a
/// folder no listed drive contains reports its own filesystem's byte counts,
/// with `StorageType` `Unknown` and no `DeviceId`, where upstream's
/// `bestMatch is null` throw reports `-1`. That happens only where the mount
/// table cannot be read (only `/proc/mounts` and `/etc/mtab` are read, which
/// macOS lacks), a chroot hides `/`, or a Windows folder is a UNC path
/// (`\\server\share`) no drive letter holds, and there the `-1` would also
/// refuse every backup (`free_space_of`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FsStorageProbe;

impl FsStorageProbe {
    /// Probes one path against an already-read drive table.
    fn probe_with(mounts: &[crate::mount_table::MountEntry], path: &str) -> FolderStorageInfo {
        // The C# catch arm.
        let catch = || FolderStorageInfo {
            path: path.to_owned(),
            resolved_path: path.to_owned(),
            free_space: -1,
            used_space: -1,
            storage_type: None,
            device_id: None,
        };
        let Ok(resolved_path) = resolve_path(path) else {
            return catch();
        };
        let resolved_path = resolved_path.to_string_lossy().into_owned();
        // No containing drive (a mount table this platform cannot read, a
        // chroot that hides `/`, a UNC path): upstream's `bestMatch is null`
        // throws into the catch arm, but the folder's own byte counts are the
        // better answer. `DriveType.Unknown` is the C# table's default arm.
        let mount = crate::mount_table::mount_for_path(mounts, &resolved_path);
        let Some((free_space, used_space)) = disk_usage(mount.map_or(path, |m| m.target.as_str()))
        else {
            return catch();
        };
        FolderStorageInfo {
            path: path.to_owned(),
            resolved_path,
            free_space,
            used_space,
            storage_type: Some(
                mount
                    .map_or(crate::mount_table::DriveType::Unknown, |m| m.drive_type)
                    .to_string(),
            ),
            device_id: mount.map(|m| m.target.clone()),
        }
    }

    /// [`probe_with`](Self::probe_with), with the byte counts read on the
    /// folder itself, as `new DriveInfo(path)` reads them on Unix
    /// (`statvfs(path)`, no link resolution and no drive match), or `-1` when
    /// that read fails. On Windows .NET reads the folder's drive-letter root;
    /// `GetDiskFreeSpaceExW` on the folder answers the same for an ordinary
    /// folder and the real volume for one mounted into a folder.
    fn probe_folder_with(
        mounts: &[crate::mount_table::MountEntry],
        path: &str,
    ) -> FolderStorageInfo {
        let (free_space, used_space) = disk_usage(path).unwrap_or((-1, -1));
        FolderStorageInfo {
            free_space,
            used_space,
            ..Self::probe_with(mounts, path)
        }
    }
}

impl StorageProbe for FsStorageProbe {
    fn probe(&self, path: &str) -> FolderStorageInfo {
        Self::probe_with(&crate::mount_table::read_mount_table(), path)
    }

    fn probe_all(&self, paths: &[String]) -> Vec<FolderStorageInfo> {
        let mounts = crate::mount_table::read_mount_table();
        paths.iter().map(|p| Self::probe_with(&mounts, p)).collect()
    }

    fn probe_folder(&self, path: &str) -> FolderStorageInfo {
        Self::probe_folder_with(&crate::mount_table::read_mount_table(), path)
    }
}

/// `StorageHelper.ResolvePath`: rebuilds `path` from its root, replacing each
/// component that is a link (a symlink, or a Windows junction) with its final
/// target. Every other component stays as written, unlike `canonicalize`, so a
/// folder on a mapped network drive stays `Z:\…`, on drive `Z:\`, instead of
/// becoming its UNC path, which no drive root prefixes. Errs where .NET's
/// `ResolveLinkTarget` throws: a component that does not exist.
///
/// A relative path is made absolute first. On Unix `..` then leaves the folder
/// resolved so far, as the OS does (`std::path::absolute` keeps it, so a
/// configured directory may hold one); on Windows `absolute` already removed
/// it, as Win32's `GetFullPathNameW` does. Upstream keeps both as written,
/// which no drive root prefixes.
fn resolve_path(path: &str) -> std::io::Result<std::path::PathBuf> {
    use std::path::Component;

    let mut current = std::path::PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            // Every link before it was already replaced by its target.
            Component::ParentDir => {
                current.pop();
            }
            // Upstream walks the parts after the root, never the root itself.
            Component::Normal(_) => {
                current.push(component);
                if current.symlink_metadata()?.is_symlink() {
                    // `dunce` drops the `\\?\` prefix `canonicalize` gives on
                    // Windows, as .NET's `GetFinalLinkTarget` trims it.
                    current = dunce::canonicalize(&current)?;
                }
            }
            _ => current.push(component),
        }
    }
    Ok(current)
}

/// The free space each common path must have: `StorageHelper.TwoGigabyte`,
/// copied verbatim (it is `int.MaxValue`, one byte short of 2 GiB).
pub const TWO_GIGABYTE: i64 = 2_147_483_647;

/// Checks that the data, cache and program-data paths each have
/// [`TWO_GIGABYTE`] free, creating each first. Port of
/// `StorageHelper.TestCommonPathsForStorageCapacity`, which Jellyfin runs at
/// startup and again before it applies a restore.
///
/// One deliberate difference: free space the probe cannot read (`-1`: a
/// failed `statvfs` or `GetDiskFreeSpaceExW` on the folder) is logged and
/// passed, where upstream's `DriveInfo` throws. A check that
/// cannot do its job must not refuse the boot: the server would never start,
/// and a rolling update that keeps the old pod until the new one is ready
/// would never complete. A path that is not valid UTF-8 is not checked
/// either, with a warning: the probe takes a `&str`, and .NET could not name
/// that folder.
///
/// # Errors
///
/// A [`ServiceError`] with upstream's message when a path has less than the
/// minimum free, or when a path cannot be created.
pub fn test_common_paths_for_storage_capacity(
    probe: &dyn StorageProbe,
    data_path: &std::path::Path,
    cache_path: &std::path::Path,
    program_data_path: &std::path::Path,
) -> Result<(), ServiceError> {
    for path in [data_path, cache_path, program_data_path] {
        test_data_directory_size(probe, path, TWO_GIGABYTE)?;
    }
    Ok(())
}

/// `StorageHelper.TestDataDirectorySize`.
fn test_data_directory_size(
    probe: &dyn StorageProbe,
    path: &std::path::Path,
    threshold: i64,
) -> Result<(), ServiceError> {
    tracing::debug!(path = %path.display(), "checking a path for storage capacity");
    std::fs::create_dir_all(path)
        .map_err(|e| ServiceError::backend(format!("cannot create `{}`: {e}", path.display())))?;
    let Some(utf8) = path.to_str() else {
        tracing::warn!(
            path = %path.display(),
            "a storage path that is not valid UTF-8 cannot be probed, so it is not checked"
        );
        return Ok(());
    };
    let info = probe.probe_folder(utf8);
    if info.free_space < 0 {
        tracing::warn!(
            path = %path.display(),
            minimum = %humanize_storage_size(threshold),
            "the free space of a storage path cannot be read, so its minimum free space is not checked"
        );
        return Ok(());
    }
    if info.free_space < threshold {
        return Err(ServiceError::backend(format!(
            "The path `{}` has insufficient free space. Available: {}, Required: {}.",
            path.display(),
            humanize_storage_size(info.free_space),
            humanize_storage_size(threshold)
        )));
    }
    tracing::info!(
        path = %path.display(),
        storage_type = info.storage_type.as_deref().unwrap_or("Unknown"),
        free = %humanize_storage_size(info.free_space),
        minimum = %humanize_storage_size(threshold),
        "storage path checked: its free space is over the minimum"
    );
    Ok(())
}

/// A byte count in its largest binary unit, to one decimal: `1.5KiB`, `2GiB`.
/// Port of `StorageHelper.HumanizeStorageSize`: `Math.Round` to one decimal
/// rounds half to even, and an invariant `double.ToString()` drops a `.0`,
/// which Rust's `f64` `Display` matches.
#[must_use]
pub fn humanize_storage_size(byte_count: i64) -> String {
    const SUFFIXES: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if byte_count == 0 {
        return format!("0{}", SUFFIXES[0]);
    }
    // Precision loss is irrelevant: the value is rounded to one decimal.
    #[allow(clippy::cast_precision_loss)]
    let bytes = byte_count.unsigned_abs() as f64;
    // `floor(log1024(bytes))` is 0..=6 for any `i64`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let place = bytes.log(1024.0).floor() as usize;
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    let num = (bytes / 1024f64.powi(place as i32) * 10.0).round_ties_even() / 10.0;
    #[allow(clippy::cast_precision_loss)]
    let signed = byte_count.signum() as f64 * num;
    format!("{signed}{}", SUFFIXES[place])
}

/// Returns `(free_space, used_space)` in bytes for the filesystem at `path`
/// ([`disk_space`](crate::mount_table::disk_space): `AvailableFreeSpace` and
/// `TotalSize - AvailableFreeSpace`), or `None` when the query fails — the
/// condition under which the C# `DriveInfo` property access throws and
/// `StorageHelper` reports `-1`.
fn disk_usage(path: &str) -> Option<(i64, i64)> {
    let (available, total) = crate::mount_table::disk_space(path)?;
    Some(usage(available, total))
}

/// `(AvailableFreeSpace, TotalSize - AvailableFreeSpace)` as .NET's `long`s,
/// a count past `i64::MAX` held at it.
fn usage(available: u64, total: u64) -> (i64, i64) {
    let bytes = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
    (
        bytes(available),
        bytes(total).saturating_sub(bytes(available)),
    )
}

/// Supplies the per-library storage folders.
///
/// Stands in for `ILibraryManager.GetVirtualFolders()`. Async because the real
/// provider reads the libraries from the virtual-folder manager (its snapshot,
/// listed from disk when a change dropped it); the default [`NoLibraries`]
/// reports none.
#[async_trait]
pub trait LibraryStorageProvider: Send + Sync {
    /// The libraries and their on-disk locations, as `(id, name, paths)`.
    async fn libraries(&self) -> Vec<(uuid::Uuid, String, Vec<String>)>;
}

/// A [`LibraryStorageProvider`] that reports no libraries.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoLibraries;

#[async_trait]
impl LibraryStorageProvider for NoLibraries {
    async fn libraries(&self) -> Vec<(uuid::Uuid, String, Vec<String>)> {
        Vec::new()
    }
}

/// The concrete system manager.
pub struct FerrofinSystemManager {
    application_host: Arc<dyn ServerApplicationHost>,
    configuration_manager: Arc<dyn ServerConfigurationManager>,
    paths: Arc<FerrofinServerApplicationPaths>,
    lifecycle: Arc<dyn LifecycleController>,
    storage_probe: Arc<dyn StorageProbe>,
    library_storage: Arc<dyn LibraryStorageProvider>,
    /// `IInstallationManager`: the packages installed since the boot.
    installations: Arc<dyn PluginManager>,
    facts: SystemHostFacts,
    /// The live database, for `snapshot_database` (`None` until the
    /// composition root injects it; tests run without one).
    db: Option<ferrofin_db::Database>,
}

impl std::fmt::Debug for FerrofinSystemManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinSystemManager")
            .field("facts", &self.facts)
            .finish_non_exhaustive()
    }
}

impl FerrofinSystemManager {
    /// Creates a system manager with the default real-filesystem storage probe,
    /// no library storage provider and no installation manager.
    #[must_use]
    pub fn new(
        application_host: Arc<dyn ServerApplicationHost>,
        configuration_manager: Arc<dyn ServerConfigurationManager>,
        paths: Arc<FerrofinServerApplicationPaths>,
        lifecycle: Arc<dyn LifecycleController>,
        facts: SystemHostFacts,
    ) -> Self {
        Self {
            application_host,
            configuration_manager,
            paths,
            lifecycle,
            storage_probe: Arc::new(FsStorageProbe),
            library_storage: Arc::new(NoLibraries),
            installations: Arc::new(DisabledPluginManager),
            facts,
            db: None,
        }
    }

    /// Injects the plugin manager whose installs `CompletedInstallations` lists
    /// (`IInstallationManager.CompletedInstallations`).
    #[must_use]
    pub fn with_installation_manager(mut self, installations: Arc<dyn PluginManager>) -> Self {
        self.installations = installations;
        self
    }

    /// Injects the live database so `snapshot_database` can copy it.
    #[must_use]
    pub fn with_database(mut self, db: ferrofin_db::Database) -> Self {
        self.db = Some(db);
        self
    }

    /// Overrides the storage probe (tests inject a fake).
    #[must_use]
    pub fn with_storage_probe(mut self, probe: Arc<dyn StorageProbe>) -> Self {
        self.storage_probe = probe;
        self
    }

    /// Overrides the library storage provider (tests / the composition root
    /// inject a real one).
    #[must_use]
    pub fn with_library_storage(mut self, provider: Arc<dyn LibraryStorageProvider>) -> Self {
        self.library_storage = provider;
        self
    }

    /// Resolves and prepares the same live transcode root as the media
    /// consumers, on the blocking pool: the preparation walks the whole tree.
    async fn transcode_path(&self) -> Result<String, ServiceError> {
        if let Some(path) = self
            .facts
            .transcoding_temp_path
            .as_ref()
            .filter(|path| !path.is_empty())
        {
            ferrofin_traits::system::prepare_transcode_directory_off_runtime(
                std::path::PathBuf::from(path),
            )
            .await?;
            return Ok(path.clone());
        }
        ferrofin_traits::system::prepare_transcode_path_off_runtime(self.paths.clone()).await
    }
}

#[async_trait]
impl ferrofin_traits::system::SystemManager for FerrofinSystemManager {
    async fn get_system_info(&self, request: &RequestContext) -> Result<SystemInfo, ServiceError> {
        let cfg = self.configuration_manager.configuration().await?;
        let local_address = self.application_host.get_smart_api_url(request).await.ok();
        let transcode = self.transcode_path().await?;
        let internal_metadata = self.paths.internal_metadata_path();

        #[allow(deprecated)]
        Ok(SystemInfo {
            local_address,
            server_name: Some(self.application_host.friendly_name()),
            version: self.facts.version.clone(),
            product_name: self.facts.product_name.clone(),
            id: self.facts.system_id.clone(),
            startup_wizard_completed: Some(cfg.is_startup_wizard_completed),
            package_name: self.facts.package_name.clone(),
            has_pending_restart: self.lifecycle.has_pending_restart(),
            is_shutting_down: self.lifecycle.is_shutting_down(),
            supports_library_monitor: true,
            web_socket_port_number: i32::from(self.application_host.http_port()),
            completed_installations: self.installations.completed_installations(),
            program_data_path: Some(self.paths.program_data_path()),
            web_path: Some(self.paths.web_path()),
            items_by_name_path: Some(internal_metadata.clone()),
            internal_metadata_path: Some(internal_metadata),
            cache_path: Some(self.paths.cache_path()),
            log_path: Some(self.paths.log_directory_path()),
            transcoding_temp_path: Some(transcode),
            cast_receiver_applications: Some(cfg.cast_receiver_applications.clone()),
            // The obsolete members keep upstream's initialisers (`SystemInfo::default`).
            ..Default::default()
        })
    }

    async fn get_public_system_info(
        &self,
        request: &RequestContext,
    ) -> Result<PublicSystemInfo, ServiceError> {
        let cfg = self.configuration_manager.configuration().await?;
        let local_address = self.application_host.get_smart_api_url(request).await.ok();
        Ok(PublicSystemInfo {
            version: self.facts.version.clone(),
            product_name: self.facts.product_name.clone(),
            id: self.facts.system_id.clone(),
            server_name: Some(self.application_host.friendly_name()),
            local_address,
            startup_wizard_completed: Some(cfg.is_startup_wizard_completed),
            // `OperatingSystem` keeps upstream's `""` (`PublicSystemInfo::default`).
            ..Default::default()
        })
    }

    async fn restart(&self) -> Result<(), ServiceError> {
        self.lifecycle.stop(true).await
    }

    async fn shutdown(&self) -> Result<(), ServiceError> {
        self.lifecycle.stop(false).await
    }

    async fn snapshot_database(&self, dest: &std::path::Path) -> Result<(), ServiceError> {
        let Some(db) = &self.db else {
            return Ok(());
        };
        db.backup_to(dest, ferrofin_health::build_version())
            .await
            .map_err(|e| ServiceError::backend(format!("database snapshot: {e}")))
    }

    async fn postgres_table_bytes(&self) -> Result<i64, ServiceError> {
        let Some(db) = &self.db else {
            return Ok(0);
        };
        db.postgres_table_bytes()
            .await
            .map_err(|e| ServiceError::backend(format!("database size: {e}")))
    }

    async fn free_space_of(&self, path: &std::path::Path) -> i64 {
        // `statvfs` (and the mount-table read) can block on a stalled network
        // filesystem, so it stays off the runtime's workers.
        let probe = Arc::clone(&self.storage_probe);
        let path = path.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || probe.probe(&path).free_space)
            .await
            .unwrap_or(-1)
    }

    async fn get_system_storage_info(&self) -> Result<SystemStorageInfo, ServiceError> {
        // Every folder goes through one `probe_all` pass so the real probe reads
        // the mount table once per request rather than once per folder.
        let library_folders = self.library_storage.libraries().await;
        let mut paths = vec![
            self.paths.program_data_path(),
            self.paths.web_path(),
            self.paths.image_cache_path(),
            self.paths.cache_path(),
            self.paths.log_directory_path(),
            self.paths.internal_metadata_path(),
            self.transcode_path().await?,
        ];
        for (_, _, folders) in &library_folders {
            paths.extend(folders.iter().cloned());
        }

        // `statvfs` (and the mount-table read) can block on a stalled network
        // filesystem, so the probe stays off the runtime's workers.
        let probe = Arc::clone(&self.storage_probe);
        let mut probed = tokio::task::spawn_blocking(move || probe.probe_all(&paths))
            .await
            .map_err(|e| ServiceError::backend(format!("storage probe: {e}")))?
            .into_iter();
        let mut next = || probed.next().unwrap_or_default();
        let program_data_folder = next();
        let web_folder = next();
        let image_cache_folder = next();
        let cache_folder = next();
        let log_folder = next();
        let internal_metadata_folder = next();
        let transcoding_temp_folder = next();

        let libraries = library_folders
            .into_iter()
            .map(|(id, name, folders)| LibraryStorageInfo {
                id,
                name,
                folders: folders.iter().map(|_| next()).collect(),
            })
            .collect();

        Ok(SystemStorageInfo {
            program_data_folder,
            web_folder,
            image_cache_folder,
            cache_folder,
            log_folder,
            internal_metadata_folder,
            transcoding_temp_folder,
            libraries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::app_paths::test_paths;
    use crate::application_host::{FerrofinServerApplicationHost, HostNetworkInfo};
    use crate::configuration_manager::FerrofinServerConfigurationManager;
    use ferrofin_traits::system::SystemManager as _;

    #[derive(Default)]
    struct FakeLifecycle {
        stopped_restart: std::sync::Mutex<Option<bool>>,
        pending: AtomicBool,
    }
    #[async_trait]
    impl LifecycleController for FakeLifecycle {
        async fn stop(&self, restart: bool) -> Result<(), ServiceError> {
            *self.stopped_restart.lock().unwrap() = Some(restart);
            Ok(())
        }
        fn has_pending_restart(&self) -> bool {
            self.pending.load(Ordering::SeqCst)
        }
        fn mark_restart_required(&self) {
            self.pending.store(true, Ordering::SeqCst);
        }
        fn is_shutting_down(&self) -> bool {
            false
        }
    }

    struct SizedProbe;
    impl StorageProbe for SizedProbe {
        fn probe(&self, path: &str) -> FolderStorageInfo {
            FolderStorageInfo {
                path: path.to_owned(),
                resolved_path: path.to_owned(),
                free_space: 100,
                used_space: 50,
                ..Default::default()
            }
        }
    }

    async fn build() -> (FerrofinSystemManager, Arc<FakeLifecycle>) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.keep();
        let paths = test_paths(&root);
        let cfg = Arc::new(
            FerrofinServerConfigurationManager::load(Arc::clone(&paths))
                .await
                .expect("config"),
        );
        let host: Arc<dyn ServerApplicationHost> = Arc::new(FerrofinServerApplicationHost::new(
            Arc::clone(&cfg) as Arc<dyn ServerConfigurationManager>,
            HostNetworkInfo::default(),
            "test-machine",
        ));
        let lifecycle = Arc::new(FakeLifecycle::default());
        let facts = SystemHostFacts {
            version: Some("10.9.0".to_owned()),
            product_name: Some("Ferrofin".to_owned()),
            system_id: Some("abc123".to_owned()),
            package_name: Some("ferrofin-docker".to_owned()),
            transcoding_temp_path: None,
        };
        let mgr = FerrofinSystemManager::new(
            host,
            Arc::clone(&cfg) as Arc<dyn ServerConfigurationManager>,
            paths,
            Arc::clone(&lifecycle) as Arc<dyn LifecycleController>,
            facts,
        )
        .with_storage_probe(Arc::new(SizedProbe));
        (mgr, lifecycle)
    }

    #[tokio::test]
    #[allow(
        deprecated,
        reason = "verify the legacy SystemInfo path beside the current storage projection"
    )]
    async fn system_reports_the_live_transcode_root_and_storage_together() {
        let (mgr, _) = build().await;
        let root = tempfile::tempdir().expect("transcode root");
        for child in ["first", "second"] {
            let transcode = root.path().join(child);
            mgr.paths
                .set_transcode_path(Some(transcode.to_str().expect("path")));
            let info = mgr
                .get_system_info(&RequestContext::default())
                .await
                .expect("info");
            let storage = mgr.get_system_storage_info().await.expect("storage");
            assert_eq!(info.transcoding_temp_path.as_deref(), transcode.to_str());
            assert_eq!(
                storage.transcoding_temp_folder.path,
                transcode.to_string_lossy()
            );
            assert!(transcode.join(".jellyfin-transcode").is_file());
        }
        mgr.paths.set_transcode_path(None);
        let info = mgr
            .get_system_info(&RequestContext::default())
            .await
            .expect("default info");
        assert_eq!(info.transcoding_temp_path, Some(mgr.paths.transcode_path()));
    }

    #[tokio::test]
    async fn system_info_carries_host_and_config_facts() {
        let (mgr, _) = build().await;
        let info = mgr
            .get_system_info(&RequestContext::default())
            .await
            .unwrap();
        assert_eq!(info.version.as_deref(), Some("10.9.0"));
        assert_eq!(info.id.as_deref(), Some("abc123"));
        assert_eq!(info.server_name.as_deref(), Some("test-machine"));
        assert_eq!(info.web_socket_port_number, 8096);
        assert!(info.supports_library_monitor);
        assert_eq!(info.startup_wizard_completed, Some(false));
    }

    #[tokio::test]
    async fn public_info_is_the_unauthenticated_subset() {
        let (mgr, _) = build().await;
        let info = mgr
            .get_public_system_info(&RequestContext::default())
            .await
            .unwrap();
        assert_eq!(info.version.as_deref(), Some("10.9.0"));
        assert_eq!(info.product_name.as_deref(), Some("Ferrofin"));
        assert_eq!(info.server_name.as_deref(), Some("test-machine"));
    }

    /// `SystemInfo.cs`/`PublicSystemInfo.cs`: the obsolete members the server
    /// never sets go out at their initialisers, not the host's facts.
    #[tokio::test]
    async fn obsolete_members_keep_upstreams_fixed_values() {
        let (mgr, _) = build().await;
        let info = serde_json::to_value(
            mgr.get_system_info(&RequestContext::default())
                .await
                .unwrap(),
        )
        .unwrap();
        for (field, value) in [
            ("OperatingSystem", serde_json::json!("")),
            ("OperatingSystemDisplayName", serde_json::json!("")),
            ("CanSelfRestart", serde_json::json!(true)),
            ("CanLaunchWebBrowser", serde_json::json!(false)),
            ("EncoderLocation", serde_json::json!("System")),
            ("SystemArchitecture", serde_json::json!("X64")),
        ] {
            assert_eq!(info[field], value, "{field}");
        }
        let public = serde_json::to_value(
            mgr.get_public_system_info(&RequestContext::default())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(public["OperatingSystem"], serde_json::json!(""));
    }

    #[tokio::test]
    async fn restart_and_shutdown_set_the_flag() {
        let (mgr, lifecycle) = build().await;
        mgr.restart().await.unwrap();
        assert_eq!(*lifecycle.stopped_restart.lock().unwrap(), Some(true));
        mgr.shutdown().await.unwrap();
        assert_eq!(*lifecycle.stopped_restart.lock().unwrap(), Some(false));
    }

    #[tokio::test]
    async fn storage_info_probes_every_folder() {
        let (mgr, _) = build().await;
        let storage = mgr.get_system_storage_info().await.unwrap();
        assert_eq!(storage.program_data_folder.free_space, 100);
        assert_eq!(storage.cache_folder.used_space, 50);
        assert!(storage.libraries.is_empty(), "{:?}", storage.libraries);
        assert!(storage.transcoding_temp_folder.path.ends_with("transcodes"));
    }

    /// A probe that answers only once the runtime has run another task while
    /// it blocks, as a `statvfs` on a stalled network mount would block.
    struct GatedProbe {
        started: Arc<tokio::sync::Notify>,
        ack: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl StorageProbe for GatedProbe {
        fn probe(&self, path: &str) -> FolderStorageInfo {
            SizedProbe.probe(path)
        }

        fn probe_all(&self, paths: &[String]) -> Vec<FolderStorageInfo> {
            self.started.notify_one();
            let acked = self
                .ack
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok();
            paths
                .iter()
                .map(|path| FolderStorageInfo {
                    free_space: if acked { 100 } else { -1 },
                    ..SizedProbe.probe(path)
                })
                .collect()
        }
    }

    /// The storage probe runs on the blocking pool: on the (single) runtime
    /// thread it would starve the task that lets it answer.
    #[tokio::test]
    async fn storage_info_probes_off_the_runtime() {
        let (mgr, _) = build().await;
        let started = Arc::new(tokio::sync::Notify::new());
        let (ack, ack_rx) = std::sync::mpsc::channel();
        let mgr = mgr.with_storage_probe(Arc::new(GatedProbe {
            started: Arc::clone(&started),
            ack: std::sync::Mutex::new(ack_rx),
        }));
        tokio::spawn(async move {
            started.notified().await;
            ack.send(()).unwrap();
        });
        let storage = mgr.get_system_storage_info().await.unwrap();
        assert_eq!(storage.program_data_folder.free_space, 100);
    }

    /// The backup's free-space check reads the storage probe's free space.
    #[tokio::test]
    async fn free_space_of_reports_the_probed_free_space() {
        let (mgr, _) = build().await;
        assert_eq!(
            mgr.free_space_of(std::path::Path::new("/backups")).await,
            100
        );
    }

    #[tokio::test]
    #[allow(deprecated)] // Both dashboard API generations must report the same roots.
    async fn dashboard_info_and_storage_follow_effective_directory_changes() {
        let (mgr, _) = build().await;
        let original = mgr.configuration_manager.configuration().await.unwrap();
        let before = mgr.get_system_storage_info().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let metadata = root.path().join("metadata");
        std::fs::create_dir(&cache).unwrap();
        std::fs::create_dir(&metadata).unwrap();
        let mut changed = (*original).clone();
        changed.cache_path = Some(cache.to_string_lossy().into_owned());
        changed.metadata_path = metadata.to_string_lossy().into_owned();
        mgr.configuration_manager
            .update_configuration(&changed)
            .await
            .unwrap();
        let info = mgr
            .get_system_info(&RequestContext::default())
            .await
            .unwrap();
        let storage = mgr.get_system_storage_info().await.unwrap();
        assert_eq!(
            info.cache_path.as_deref(),
            Some(storage.cache_folder.path.as_str())
        );
        assert_eq!(
            info.internal_metadata_path.as_deref(),
            Some(storage.internal_metadata_folder.path.as_str())
        );
        assert_eq!(storage.cache_folder.path, cache.to_string_lossy());
        assert_eq!(
            storage.image_cache_folder.path,
            cache.join("images").to_string_lossy()
        );
        assert_eq!(
            storage.internal_metadata_folder.path,
            metadata.to_string_lossy()
        );
        assert_eq!(
            storage.transcoding_temp_folder.path,
            cache.join("transcodes").to_string_lossy()
        );
        mgr.configuration_manager
            .update_configuration(&original)
            .await
            .unwrap();
        let cleared = mgr.get_system_storage_info().await.unwrap();
        assert_eq!(
            cleared.cache_folder.path, storage.cache_folder.path,
            "cache reset needs restart"
        );
        assert_eq!(
            cleared.internal_metadata_folder.path,
            before.internal_metadata_folder.path
        );
    }

    // The real filesystem probe reports the live free/used bytes of the disk the
    // path is on — a booted server no longer shows every folder as 0 bytes.
    #[cfg(unix)]
    #[test]
    fn fs_probe_reports_real_disk_usage() {
        let dir = std::env::temp_dir();
        let info = FsStorageProbe.probe(&dir.to_string_lossy());
        assert!(info.free_space > 0, "free space should be non-zero");
        assert!(info.used_space > 0, "used space should be non-zero");
    }

    /// C#: `UsedSpace = driveInfo.TotalSize - driveInfo.AvailableFreeSpace`.
    /// `FreeSpace + UsedSpace` must therefore be the filesystem's *total* size —
    /// which is what makes the field comparable byte-for-byte between two
    /// servers on the same host. Subtracting `f_bfree` instead of `f_bavail`
    /// (the bug this replaced) makes the sum short by the root reservation.
    #[cfg(unix)]
    #[test]
    fn fs_probe_used_plus_free_is_the_filesystem_total() {
        use std::os::unix::ffi::OsStrExt;

        let dir = std::env::temp_dir();
        let info = FsStorageProbe.probe(&dir.to_string_lossy());

        let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).expect("cstring");
        // SAFETY: `stat` is fully written by `statvfs` before it is read.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::statvfs(c_path.as_ptr(), std::ptr::from_mut(&mut stat)) },
            0
        );
        let total = i64::try_from(i128::from(stat.f_blocks) * i128::from(stat.f_frsize))
            .expect("total fits");
        // `f_blocks` is stable; `f_bavail` is not — other tests write to the
        // temp filesystem concurrently, so the two statvfs calls here and in
        // the probe can legitimately disagree on free space. Assert the
        // identity that matters (used includes the root reservation, so
        // free + used is the whole filesystem) and sane bounds, not equality
        // with a second, later sample.
        assert_eq!(info.free_space + info.used_space, total);
        assert!(info.free_space >= 0 && info.used_space >= 0);
        assert!(info.free_space <= total);
    }

    /// Against the live mount table, `DeviceId` is a mount point containing the
    /// resolved path. `StorageType` is `DriveType.ToString()`, always a value
    /// (`Unknown` is the table's default arm), never a missing key.
    #[cfg(unix)]
    #[test]
    fn fs_probe_reports_device_id_and_storage_type() {
        let dir = std::env::temp_dir();
        let path = format!("{}/.", dir.to_string_lossy());
        let info = FsStorageProbe.probe(&path);
        let device_id = info.device_id.expect("device id");
        assert!(
            std::path::Path::new(&info.resolved_path).starts_with(&device_id),
            "{device_id} does not contain {}",
            info.resolved_path
        );
        let storage_type = info.storage_type.expect("storage type");
        assert!(
            [
                "Fixed",
                "Network",
                "Removable",
                "Ram",
                "CDRom",
                "Unknown",
                "NoRootDirectory"
            ]
            .contains(&storage_type.as_str()),
            "unexpected DriveType string {storage_type}"
        );
    }

    /// v12's `GetFreeSpaceOf` reports the deepest mount containing the resolved
    /// path: its mount point is `DeviceId` and its type is `StorageType`. A
    /// mount table with no containing mount keeps the folder's byte counts with
    /// no `DeviceId` (upstream throws into its catch arm there).
    #[cfg(unix)]
    #[test]
    fn fs_probe_reports_the_containing_mount_point_as_device_id() {
        use crate::mount_table::MountEntry;
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .expect("temp dir")
            .to_string_lossy()
            .into_owned();
        let mount = |target: &str, fs_type: &str| MountEntry {
            target: target.to_owned(),
            drive_type: crate::mount_table::drive_type(fs_type),
        };
        let path = format!("{dir}/.");
        let mounts = [mount("/", "ext4"), mount(&dir, "tmpfs")];
        let info = FsStorageProbe::probe_with(&mounts, &path);
        assert_eq!(info.path, path);
        assert_eq!(info.device_id.as_deref(), Some(dir.as_str()));
        assert_eq!(info.storage_type.as_deref(), Some("Ram"));
        assert!(info.free_space >= 0);

        let info = FsStorageProbe::probe_with(&mounts[..1], &path);
        assert_eq!(info.device_id.as_deref(), Some("/"));
        assert_eq!(info.storage_type.as_deref(), Some("Fixed"));

        let info = FsStorageProbe::probe_with(&[], &path);
        assert!(info.free_space >= 0);
        assert_eq!(info.storage_type.as_deref(), Some("Unknown"));
        assert_eq!(info.device_id, None);
    }

    /// The C# catch arm: a path that does not exist makes `AvailableFreeSpace`
    /// throw, and `StorageHelper` reports `-1`/`-1` with both optional keys
    /// null. Ferrofin used to walk up to the nearest existing ancestor and
    /// report that filesystem's real byte counts, which C# never does.
    #[cfg(unix)]
    #[test]
    fn fs_probe_reports_minus_one_for_a_missing_folder() {
        let missing = "/nonexistent-ferrofin-parity-probe/deeper/still";
        assert!(!std::path::Path::new(missing).exists());
        let info = FsStorageProbe.probe(missing);
        assert_eq!(info.path, missing);
        assert_eq!(info.free_space, -1);
        assert_eq!(info.used_space, -1);
        assert_eq!(info.storage_type, None);
        assert_eq!(info.device_id, None);
        // Upstream's catch arm reports the path as given, never a resolved one.
        assert_eq!(info.resolved_path, missing);
    }

    /// `ResolvePath`: a component that is a link is replaced by its final
    /// target, every other component stays as written, and a component that
    /// does not exist is an error (upstream's `ResolveLinkTarget` throws).
    #[cfg(unix)]
    #[test]
    fn resolve_path_follows_links_and_keeps_the_rest() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(root.path()).expect("canonical");
        let media = base.join("media");
        std::fs::create_dir_all(media.join("movies")).expect("mkdir");
        std::os::unix::fs::symlink(&media, base.join("link")).expect("symlink");
        std::os::unix::fs::symlink(base.join("link"), base.join("chain")).expect("symlink");

        let resolve = |path: std::path::PathBuf| resolve_path(&path.to_string_lossy());
        assert_eq!(
            resolve(media.join("movies")).expect("plain"),
            media.join("movies")
        );
        assert_eq!(
            resolve(base.join("link/movies")).expect("link"),
            media.join("movies")
        );
        // `returnFinalTarget: true`: a chain of links ends at its last target.
        assert_eq!(resolve(base.join("chain")).expect("chain"), media);
        assert!(resolve(base.join("link/missing")).is_err());
        assert_eq!(
            resolve_path("/").expect("root"),
            std::path::PathBuf::from("/")
        );
        // `..` leaves the link's target, as the OS does, not the link's folder.
        let other = base.join("other");
        std::fs::create_dir_all(other.join("inner")).expect("mkdir");
        std::os::unix::fs::symlink(other.join("inner"), base.join("inner-link")).expect("symlink");
        assert_eq!(resolve(base.join("inner-link/..")).expect("parent"), other);
        assert_eq!(
            resolve(base.join("link/../media/movies")).expect("parent"),
            media.join("movies")
        );
        // A relative path is resolved from the working directory.
        let relative = resolve_path("src").expect("relative");
        assert!(
            relative.is_absolute() && relative.ends_with("src"),
            "{relative:?}"
        );
    }

    #[rstest::rstest]
    #[case::empty(0, 0, (0, 0))]
    #[case::used_includes_the_reservation(10, 100, (10, 90))]
    #[case::past_i64_max(u64::MAX, u64::MAX, (i64::MAX, 0))]
    #[case::total_past_i64_max(5, u64::MAX, (5, i64::MAX - 5))]
    fn usage_is_available_and_total_less_available(
        #[case] available: u64,
        #[case] total: u64,
        #[case] want: (i64, i64),
    ) {
        assert_eq!(usage(available, total), want);
    }

    /// The byte counts are the matched drive's (`bestMatch.AvailableFreeSpace`
    /// and `TotalSize`), read on its root.
    #[cfg(unix)]
    #[test]
    fn fs_probe_reads_the_matched_drives_bytes() {
        use crate::mount_table::{DriveType, MountEntry};
        let root = [MountEntry {
            target: "/".to_owned(),
            drive_type: DriveType::Fixed,
        }];
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        let info = FsStorageProbe::probe_with(&root, &dir);
        let (_, total) = crate::mount_table::disk_space("/").expect("statvfs /");
        assert_eq!(
            info.free_space + info.used_space,
            i64::try_from(total).expect("fits")
        );
    }

    /// A folder reached through a link reports the drive its target is on.
    #[cfg(unix)]
    #[test]
    fn fs_probe_reports_the_drive_of_a_links_target() {
        use crate::mount_table::{DriveType, MountEntry};
        let root = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(root.path()).expect("canonical");
        let disk = base.join("disk");
        std::fs::create_dir_all(disk.join("movies")).expect("mkdir");
        std::os::unix::fs::symlink(&disk, base.join("link")).expect("symlink");
        let disk = disk.to_string_lossy().into_owned();
        let mounts = [
            MountEntry {
                target: "/".to_owned(),
                drive_type: DriveType::Fixed,
            },
            MountEntry {
                target: disk.clone(),
                drive_type: DriveType::Network,
            },
        ];
        let path = base.join("link/movies").to_string_lossy().into_owned();
        let info = FsStorageProbe::probe_with(&mounts, &path);
        assert_eq!(info.path, path);
        assert_eq!(info.resolved_path, format!("{disk}/movies"));
        assert_eq!(info.device_id.as_deref(), Some(disk.as_str()));
        assert_eq!(info.storage_type.as_deref(), Some("Network"));
    }

    /// `probe_all` must answer in the same order it was asked, so the caller can
    /// destructure the seven fixed folders and then the library locations.
    #[cfg(unix)]
    #[test]
    fn fs_probe_all_preserves_order() {
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        let paths = vec![dir.clone(), "/nonexistent-ferrofin-probe".to_owned(), dir];
        let out = FsStorageProbe.probe_all(&paths);
        assert_eq!(out.len(), 3);
        assert!(out[0].free_space > 0);
        assert_eq!(out[1].free_space, -1);
        assert!(out[2].free_space > 0);
        // The same path twice: identity fields and the filesystem total must agree.
        // Free space itself is sampled twice and other tests write to the temp
        // filesystem concurrently, so exact equality of the two samples is a race.
        assert_eq!(
            (&out[0].path, &out[0].resolved_path),
            (&out[2].path, &out[2].resolved_path)
        );
        assert_eq!(
            (&out[0].storage_type, &out[0].device_id),
            (&out[2].storage_type, &out[2].device_id)
        );
        assert_eq!(
            out[0].free_space + out[0].used_space,
            out[2].free_space + out[2].used_space
        );
    }

    /// `StorageHelper.HumanizeStorageSize`: one decimal, rounded half to even
    /// (`Math.Round`), and no trailing `.0` (invariant `double.ToString()`).
    #[rstest::rstest]
    #[case(0, "0B")]
    #[case(1, "1B")]
    #[case(-1, "-1B")]
    #[case(1023, "1023B")]
    #[case(1024, "1KiB")]
    #[case(1536, "1.5KiB")]
    #[case(1280, "1.2KiB")]
    #[case(1792, "1.8KiB")]
    #[case(1_288_490_189, "1.2GiB")]
    #[case(TWO_GIGABYTE, "2GiB")]
    #[case(5_368_709_115, "5GiB")]
    fn storage_sizes_humanize_as_upstream_does(#[case] bytes: i64, #[case] expected: &str) {
        assert_eq!(humanize_storage_size(bytes), expected);
    }

    /// A probe that reports `free` bytes for every path except `low`, which
    /// gets `low_free`.
    struct FreeSpaceProbe {
        free: i64,
        low: Option<(String, i64)>,
    }
    impl StorageProbe for FreeSpaceProbe {
        fn probe(&self, path: &str) -> FolderStorageInfo {
            let free_space = match &self.low {
                Some((low, low_free)) if low == path => *low_free,
                _ => self.free,
            };
            FolderStorageInfo {
                path: path.to_owned(),
                resolved_path: path.to_owned(),
                free_space,
                storage_type: Some("Fixed".to_owned()),
                ..Default::default()
            }
        }
    }

    #[test]
    fn the_common_paths_pass_with_the_minimum_free_and_are_created() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, cache, program) = (
            tmp.path().join("p/data"),
            tmp.path().join("cache"),
            tmp.path().join("p"),
        );
        let probe = FreeSpaceProbe {
            free: TWO_GIGABYTE,
            low: None,
        };
        test_common_paths_for_storage_capacity(&probe, &data, &cache, &program).expect("enough");
        assert!(data.is_dir() && cache.is_dir() && program.is_dir());
    }

    #[test]
    fn a_common_path_short_of_the_minimum_is_refused_with_upstreams_message() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, cache, program) = (
            tmp.path().join("p/data"),
            tmp.path().join("cache"),
            tmp.path().join("p"),
        );
        let probe = FreeSpaceProbe {
            free: i64::MAX,
            low: Some((cache.to_string_lossy().into_owned(), TWO_GIGABYTE - 1)),
        };
        let err = test_common_paths_for_storage_capacity(&probe, &data, &cache, &program)
            .expect_err("the cache path is short");
        assert_eq!(
            err.to_string(),
            format!(
                "backend error: The path `{}` has insufficient free space. Available: 2GiB, \
                 Required: 2GiB.",
                cache.display()
            )
        );
    }

    /// A drive with room whose folder has none, as under a per-directory
    /// quota: the drive (`probe`) reports `i64::MAX` free, the folder
    /// (`probe_folder`) one byte.
    struct QuotaProbe;
    impl StorageProbe for QuotaProbe {
        fn probe(&self, path: &str) -> FolderStorageInfo {
            FolderStorageInfo {
                path: path.to_owned(),
                resolved_path: path.to_owned(),
                free_space: i64::MAX,
                ..Default::default()
            }
        }
        fn probe_folder(&self, path: &str) -> FolderStorageInfo {
            FolderStorageInfo {
                free_space: 1,
                ..self.probe(path)
            }
        }
    }

    /// The floor judges the folder's own free space (`new DriveInfo(path)`),
    /// not its drive's (gl-1864).
    #[test]
    fn the_floor_reads_the_folders_free_space_not_its_drives() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data = tmp.path().join("data");
        let err = test_common_paths_for_storage_capacity(
            &QuotaProbe,
            &data,
            &tmp.path().join("cache"),
            tmp.path(),
        )
        .expect_err("the folder is short");
        assert!(
            err.to_string().starts_with(&format!(
                "backend error: The path `{}` has insufficient free space.",
                data.display()
            )),
            "{err}"
        );
    }

    /// The real probe's floor reading takes the byte counts from the folder's
    /// own filesystem even where the drive table matches another one: here
    /// `/proc` (procfs, no blocks) under a table listing only `/`.
    #[cfg(target_os = "linux")]
    #[test]
    fn fs_probe_folder_reads_the_folders_own_filesystem() {
        use crate::mount_table::{DriveType, MountEntry};
        if crate::mount_table::disk_space("/proc") != Some((0, 0)) {
            eprintln!("skipped: /proc is not a procfs mount here");
            return;
        }
        let root = [MountEntry {
            target: "/".to_owned(),
            drive_type: DriveType::Fixed,
        }];
        let drive = FsStorageProbe::probe_with(&root, "/proc");
        assert!(drive.free_space + drive.used_space > 0, "{drive:?}");
        let folder = FsStorageProbe::probe_folder_with(&root, "/proc");
        assert_eq!((folder.free_space, folder.used_space), (0, 0));
        assert_eq!(folder.storage_type.as_deref(), Some("Fixed"));
        assert_eq!(folder.device_id.as_deref(), Some("/"));
    }

    /// A folder whose own free space cannot be read reports `-1`, which the
    /// floor treats as unreadable.
    #[cfg(unix)]
    #[test]
    fn fs_probe_folder_reports_minus_one_for_a_missing_folder() {
        let info = FsStorageProbe::probe_folder_with(&[], "/nonexistent-ferrofin-probe-folder");
        assert_eq!((info.free_space, info.used_space), (-1, -1));
    }

    /// Free space the probe cannot read is not a refusal: the boot and a
    /// pending restore go ahead, where upstream's `DriveInfo` throws.
    #[test]
    fn unreadable_free_space_does_not_refuse_the_boot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let probe = FreeSpaceProbe {
            free: -1,
            low: None,
        };
        test_common_paths_for_storage_capacity(
            &probe,
            &tmp.path().join("data"),
            &tmp.path().join("cache"),
            tmp.path(),
        )
        .expect("unknown free space is not checked");
    }

    /// A path whose free space cannot be read does not stop the others from
    /// being checked: a readable one under the minimum is still refused.
    #[test]
    fn an_unreadable_path_still_leaves_a_short_one_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, cache) = (tmp.path().join("data"), tmp.path().join("cache"));
        let probe = FreeSpaceProbe {
            free: -1,
            low: Some((cache.to_string_lossy().into_owned(), TWO_GIGABYTE - 1)),
        };
        let err = test_common_paths_for_storage_capacity(&probe, &data, &cache, tmp.path())
            .expect_err("the cache path is short");
        assert!(
            err.to_string().contains("has insufficient free space"),
            "{err}"
        );
    }

    /// A path that is not valid UTF-8 cannot reach the `&str` probe: it is not
    /// checked, as a path whose free space cannot be read is not. Linux only:
    /// macOS filesystems refuse such a name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_storage_path_is_not_checked() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let probe = FreeSpaceProbe {
            free: -1,
            low: None,
        };
        let odd = tmp.path().join(std::ffi::OsStr::from_bytes(b"data-\xff"));
        test_common_paths_for_storage_capacity(&probe, &odd, &odd, &odd)
            .expect("a path the probe cannot name is not refused");
        assert!(odd.is_dir());
    }
}
