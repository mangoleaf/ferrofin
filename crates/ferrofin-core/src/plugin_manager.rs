//! [`FerrofinPluginManager`] — the registry-backed [`PluginManager`] for the
//! compiled-in (Tier 1a) plugins and the WASM (Tier 1b) plugins the host
//! loaded at boot.
//!
//! Both are handed to this manager as [`RegisteredPlugin`] entries at the
//! composition root. The manager owns the registry plus the mutable, on-disk
//! state (per-plugin enabled flag, package repositories, per-plugin
//! configuration JSON, the install ledger) rooted at a `plugins/` directory
//! under the server config dir.
//!
//! It is also the WASM plugin installer, Jellyfin's flow:
//! [`list_packages`](PluginManager::list_packages) reads the configured
//! repositories, [`install_package`](PluginManager::install_package)
//! downloads, verifies and stages an artifact the host loads at the next
//! start (both also store the package's image, which the next start serves),
//! and [`remove_plugin`](PluginManager::remove_plugin) uninstalls a
//! WASM plugin. `remove_plugin` rejects a compiled-in extension, and, like
//! upstream, silently ignores a plugin that reports `CanUninstall: false`.
//! See `docs/EXTENSIONS.md` for the two tiers and `docs/PLUGINS_UPSTREAM.md`
//! for the compiled-in plugin design.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use async_trait::async_trait;
use ferrofin_model::net::mime_types;
use ferrofin_model::updates::{InstallationInfo, PackageInfo, RepositoryInfo, VersionInfo};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use uuid::Uuid;

use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::{
    PLUGIN_INSTALLATION_CANCELLED, PLUGIN_INSTALLED, PLUGIN_UNINSTALLED, PLUGIN_UPDATED,
};
use ferrofin_traits::plugins::{
    PluginArtifactValidator, PluginDescriptor, PluginFilesHold, PluginImage, PluginImageSource,
    PluginManager, PluginUpdateInfo, ValidatedArtifact,
};
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;

use crate::system_manager::LifecycleController;

pub use ferrofin_traits::plugins::{PluginConfigPage, RegisteredPlugin};

/// Merges runtime-loaded (WASM) plugin registrations into an existing
/// registry, enforcing its two global identifier namespaces:
///
/// - **plugin ids** — a registration whose id is already taken (a
///   compiled-in extension, or an earlier WASM plugin) is skipped whole:
///   two entries with one id would duplicate the dashboard row and make
///   config/enable/uninstall address the wrong plugin. The repository
///   install path refuses such packages up front; this covers the
///   hand-dropped-file door with the same rule.
/// - **page names** — dashboard pages are fetched by name
///   (case-insensitive, first match wins), so a page whose name is already
///   registered is dropped: the plugin loses its Settings button rather
///   than serving another plugin's HTML to the admin. Collisions cannot be
///   attributed (first-wins says nothing about who is malicious), so the
///   warning names both parties.
pub fn merge_plugin_registrations(
    registered: &mut Vec<RegisteredPlugin>,
    incoming: Vec<RegisteredPlugin>,
) {
    let mut taken_ids: std::collections::HashSet<Uuid> =
        registered.iter().map(|p| p.descriptor.id).collect();
    let mut taken_pages: std::collections::HashMap<String, Uuid> = registered
        .iter()
        .flat_map(|p| {
            p.config_pages
                .iter()
                .map(|page| (page.name.to_lowercase(), p.descriptor.id))
        })
        .collect();
    for mut plugin in incoming {
        let id = plugin.descriptor.id;
        if !taken_ids.insert(id) {
            tracing::warn!(
                plugin = %id,
                "wasm plugin id collides with an already-registered plugin; skipping it"
            );
            continue;
        }
        plugin
            .config_pages
            .retain(|page| match taken_pages.entry(page.name.to_lowercase()) {
                std::collections::hash_map::Entry::Occupied(existing) => {
                    tracing::warn!(
                        page = %page.name,
                        held_by = %existing.get(),
                        dropped_from = %id,
                        "plugin page name is already registered; dropping the later copy"
                    );
                    false
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(id);
                    true
                }
            });
        registered.push(plugin);
    }
}

/// The default cap on a plugin artifact download, in MiB
/// (`FERROFIN_MAX_PLUGIN_DOWNLOAD_MB` overrides it). Sized generously for
/// interpreter-language guests bundling their runtime; an abuse guard, not a
/// tuning knob.
const DEFAULT_PLUGIN_DOWNLOAD_MB: u32 = 128;

/// The application version assumed when the composition root wires none — the
/// Jellyfin API version Ferrofin reports from `/System/Info` (kept in step with
/// `JELLYFIN_API_VERSION` in `crates/ferrofin-api/src/openapi.rs`, which is what
/// a live server passes to
/// [`with_application_version`](FerrofinPluginManager::with_application_version)).
///
/// It is the left-hand side of upstream's compatibility test
/// `_applicationHost.ApplicationVersion < targetAbi`, so it decides which
/// manifest versions a client is offered.
const DEFAULT_APPLICATION_VERSION: &str = "12.4.0";

/// Whether `url` points at a loopback host (`localhost`, `127.x`, `[::1]`).
fn is_loopback_url(url: &str) -> bool {
    // reqwest re-exports Url but not url::Host; host_str + IpAddr parse
    // covers `localhost`, `127.x`, and bracketed `[::1]` alike.
    url.parse::<reqwest::Url>().is_ok_and(|parsed| {
        parsed.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("localhost")
                || h.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
    })
}

/// Requires an `https://` URL. The manifest checksum proves integrity, not
/// authenticity — transport security is the trust root for plugin downloads.
///
/// `loopback_ok` exempts http-to-loopback, and is granted only when the
/// *admin-configured* repository is itself loopback (a dev/test rig): a
/// remote manifest must not be able to point `sourceUrl` at localhost and
/// use the server as a blind local fetcher.
fn require_https(url: &str, loopback_ok: bool) -> Result<(), ServiceError> {
    let parsed: reqwest::Url = url
        .parse()
        .map_err(|e| ServiceError::invalid_input(format!("invalid sourceUrl `{url}`: {e}")))?;
    if parsed.scheme() == "https" {
        return Ok(());
    }
    if loopback_ok && parsed.scheme() == "http" && is_loopback_url(url) {
        return Ok(());
    }
    Err(ServiceError::invalid_input(format!(
        "plugin downloads require https (got `{url}`); http is allowed for loopback repositories only"
    )))
}

/// Cap on a repository *manifest* download. Deliberately hardcoded (unlike
/// the artifact cap): a JSON catalog is not a tuning surface, and 16 MiB is
/// orders of magnitude above any real manifest — this only exists so a
/// hostile repository can't OOM the server with a multi-GB body.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// How long a repository fetch may take end-to-end (manifest) or sit idle
/// between bytes (artifact). Without it reqwest never times out, and a
/// repository that accepts the connection and says nothing pins the task.
const REPO_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The total budget for one plugin artifact download, on top of the idle
/// timeouts: upstream's `InstallationManager.PackageDownloadTimeout`, so a
/// repository that trickles bytes cannot hold an install, or the Update
/// Plugins task, open indefinitely.
const PACKAGE_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(10);

/// Reads a response body in chunks, failing as soon as the running total
/// exceeds `cap_bytes` — `Content-Length` is advisory (absent on chunked
/// responses, and a hostile server can lie), so the streamed count is the
/// enforcement for every repository download.
async fn read_capped(
    mut response: reqwest::Response,
    cap_bytes: u64,
    url: &str,
) -> Result<Vec<u8>, ServiceError> {
    if response.content_length().is_some_and(|len| len > cap_bytes) {
        return Err(ServiceError::invalid_input(format!(
            "download from {url} exceeds the {cap_bytes}-byte limit"
        )));
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| download_error(url, e))? {
        if (bytes.len() + chunk.len()) as u64 > cap_bytes {
            return Err(ServiceError::invalid_input(format!(
                "download from {url} exceeds the {cap_bytes}-byte limit"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The error for a failed download from `url`. A timeout says so, as
/// upstream's `TimeoutException` does, rather than reqwest's generic "error
/// decoding response body". Only `url` names the source: reqwest's own copy
/// of it is dropped, so a caller passing a redacted one logs no more.
fn download_error(url: &str, e: reqwest::Error) -> ServiceError {
    if e.is_timeout() {
        ServiceError::backend(format!("downloading {url} timed out"))
    } else {
        ServiceError::backend(format!("downloading {url}: {}", e.without_url()))
    }
}

/// Lowercase-hex SHA-256 of `bytes` (the manifest `sha256` extension field).
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Downloads a plugin artifact (HTTPS required on every redirect hop —
/// loopback exempt for dev repositories; the checksum is integrity-only, so
/// the transport is the trust root), enforces `cap_bytes` on the *streamed*
/// byte count, and verifies the checksum: the `sha256` extension wins when
/// the manifest provides it, else the Jellyfin-standard MD5.
async fn download_and_verify(
    source_url: &str,
    name: &str,
    chosen: &ferrofin_model::updates::VersionInfo,
    loopback_ok: bool,
    cap_bytes: u64,
    budget: std::time::Duration,
) -> Result<Vec<u8>, ServiceError> {
    require_https(source_url, loopback_ok)?;
    // GitHub release assets 302 to a CDN, so redirects must be followed —
    // but the default policy would happily follow https → http → an internal
    // host. Re-run the transport check on every hop instead.
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > ferrofin_util::http_client::MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if require_https(attempt.url().as_str(), loopback_ok).is_ok() {
            attempt.follow()
        } else {
            attempt.error("insecure redirect target (plugin downloads require https)")
        }
    });
    // Idle timeouts, so the artifact never sits silent, and the total
    // `budget` a legitimate artifact on a slow link fits in. Otherwise
    // `NamedClient.Default`'s defaults, as `PerformPackageInstallation` has.
    let client = ferrofin_util::http_client::builder(ferrofin_health::USER_AGENT)
        .redirect(policy)
        .connect_timeout(REPO_FETCH_TIMEOUT)
        .read_timeout(REPO_FETCH_TIMEOUT)
        .timeout(budget)
        .build()
        .map_err(|e| ServiceError::backend(format!("building download client: {e}")))?;
    let response = client
        .get(source_url)
        .send()
        .await
        .map_err(|e| download_error(source_url, e))?;
    if !response.status().is_success() {
        return Err(ServiceError::backend(format!(
            "downloading {source_url}: HTTP {}",
            response.status()
        )));
    }
    let bytes = read_capped(response, cap_bytes, source_url).await?;

    if let Some(expected) = chosen.sha256.as_deref().filter(|c| !c.is_empty()) {
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(ServiceError::invalid_input(format!(
                "sha256 mismatch for {name} v{}: manifest {expected}, artifact {actual}",
                chosen.version
            )));
        }
    } else if let Some(expected) = chosen.checksum.as_deref().filter(|c| !c.is_empty()) {
        let actual = ferrofin_common::extensions::md5_hex(&bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(ServiceError::invalid_input(format!(
                "checksum mismatch for {name} v{}: manifest {expected}, artifact {actual}",
                chosen.version
            )));
        }
    } else {
        return Err(ServiceError::invalid_input(format!(
            "package {name} v{} declares no checksum",
            chosen.version
        )));
    }
    Ok(bytes)
}

/// The stem of the file a repository plugin's image is stored under, in the
/// plugin's own directory (`{plugins_dir}/{id}/`).
const IMAGE_STEM: &str = "image";

/// The name a plugin's image from `url` is stored under: [`IMAGE_STEM`] plus
/// the extension of the URL's last segment. Upstream stores the file under
/// that segment (`Path.Join(path, url.Segments[^1])`) and serves it typed by
/// its extension; here the repository picks only the extension, letters and
/// digits, so it can name neither another of the plugin's files nor a path
/// outside its directory, and only one that names an image type, so the
/// anonymous image route never answers with another (`.html`, `.js`): any
/// other is served as `application/octet-stream`, upstream's type for an
/// unknown extension.
fn image_file_name(url: &str) -> String {
    let extension = reqwest::Url::parse(url).ok().and_then(|url| {
        let segment = url.path_segments()?.next_back()?;
        let (_, extension) = segment.rsplit_once('.')?;
        (!extension.is_empty()
            && extension.bytes().all(|b| b.is_ascii_alphanumeric())
            && mime_types::is_image(mime_types::get_mime_type(&format!(".{extension}"))))
        .then(|| extension.to_owned())
    });
    extension.map_or_else(
        || IMAGE_STEM.to_owned(),
        |extension| format!("{IMAGE_STEM}.{extension}"),
    )
}

/// The image stored in a plugin's directory `dir`, if one is there and not
/// empty (`PluginManager.ImageExists`: an interrupted download may leave an
/// empty file behind).
fn stored_image(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_stem().is_some_and(|stem| stem == IMAGE_STEM)
                && std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
        })
        .min()
}

/// Copies into the directory `to`, created when missing, each entry of the
/// directory `from` it lacks, every file synced before it is in place; what
/// `to` holds stays ([`FerrofinPluginManager::move_plugin_state`]).
fn copy_missing(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_missing(&entry.path(), &target)?;
        } else if !target.try_exists()? {
            ferrofin_util::file_helper::atomic_write(&target, &std::fs::read(entry.path())?)?;
        }
    }
    Ok(())
}

/// The `InstallationInfo` `GetCompatibleVersions` builds for `version` of
/// `package`, downloaded from `source_url`.
fn installation_info(
    package: &PackageInfo,
    version: &VersionInfo,
    source_url: &str,
) -> InstallationInfo {
    InstallationInfo {
        id: package.id,
        name: Some(package.name.clone()),
        version: Some(version.version_number.clone()),
        changelog: version.changelog.clone(),
        source_url: Some(source_url.to_owned()),
        checksum: version.checksum.clone(),
        package_info: Some(package.clone()),
    }
}

/// The image [`stored_image`] finds in `dir`, served from its file and typed
/// by its extension, as `GetPluginImage` serves a manifest's `ImagePath`
/// (`PhysicalFile(imagePath, MimeTypes.GetMimeType(imagePath))`).
fn stored_plugin_image(dir: &Path) -> Option<PluginImage> {
    stored_image(dir).map(|path| PluginImage {
        content_type: mime_types::get_mime_type(&path.to_string_lossy()).to_owned(),
        source: PluginImageSource::File(path),
    })
}

/// `PluginManager.GetPlugin(id, version)`'s `p.Version.Equals(version)`: two
/// `System.Version`s, or, where one is not a version (upstream fails to
/// parse it), the strings as written.
fn same_version(a: &str, b: &str) -> bool {
    match (parse_dotnet_version(a, -1), parse_dotnet_version(b, -1)) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// Sort key for version strings: numeric segments compared numerically
/// (`10.2.0` > `9.9.9`); a prerelease (`1.0.0-rc1`) sorts *below* the
/// release it precedes (the semver rule), and remaining ties break textually.
fn version_sort_key(version: &str) -> (Vec<u64>, bool, String) {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let nums = core
        .split('.')
        .map_while(|seg| seg.parse::<u64>().ok())
        .collect();
    let is_release = !version.contains('-');
    (nums, is_release, version.to_owned())
}

/// The on-disk mutable plugin state (persisted to `{plugins_dir}/state.json`).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct PersistedState {
    /// Per-plugin enabled override, keyed by the plugin id's string form. A plugin
    /// absent here uses its descriptor's default `enabled`.
    #[serde(default)]
    enabled: BTreeMap<String, bool>,
    /// The configured package repositories.
    #[serde(default)]
    repositories: Vec<RepositoryInfo>,
    /// Each installed plugin's declared public-egress allowlist (verbatim
    /// from install-time validation), keyed by guid. An upgrade that GROWS
    /// this list is logged loudly — a plugin's network reach changing is a
    /// decision-worthy event, not background noise.
    #[serde(default)]
    installed_egress: BTreeMap<String, Vec<String>>,
    /// sha256 of every artifact ever installed, keyed plugin-guid → version.
    /// A published version is immutable: re-installing a known version whose
    /// artifact digest changed is refused (a compromised repository must
    /// publish a NEW version to ship different code — a visible act — and
    /// can never silently swap bytes under a version the admin vetted).
    #[serde(default)]
    installed_digests: BTreeMap<String, BTreeMap<String, String>>,
    /// The WASM plugin files an uninstall could not delete, by file name in
    /// the WASM plugins directory: upstream's `PluginStatus.Deleted`, which
    /// `RemovePlugin` sets when `DeletePlugin` fails. Each start deletes them
    /// before the host loads that directory
    /// ([`FerrofinPluginManager::delete_plugins_marked_deleted`]). An
    /// `OsString`, which serde writes exactly, so a name that is not UTF-8 is
    /// kept too; on Unix each is `{"Unix":[<the name's bytes>]}`, not
    /// something to write by hand.
    #[serde(default)]
    delete_on_startup: BTreeSet<OsString>,
}

/// The registry-backed plugin manager.
pub struct FerrofinPluginManager {
    /// The compiled-in plugins (immutable after construction).
    plugins: Vec<RegisteredPlugin>,
    /// The `plugins/` directory holding `state.json` and per-plugin config.
    plugins_dir: PathBuf,
    /// The mutable enabled/repository state, mirrored to `state.json`.
    state: Mutex<PersistedState>,
    /// Where installed WASM plugins are staged (`{data_dir}/plugins`) — the
    /// directory the WASM host loads from at boot. `None` = installs rejected.
    wasm_plugins_dir: Option<PathBuf>,
    /// Validates downloaded artifacts before commit (implemented by the WASM
    /// host crate; see the trait docs for why it is a seam).
    validator: Option<Arc<dyn PluginArtifactValidator>>,
    /// Flags restart-required after an install/uninstall.
    lifecycle: Option<Arc<dyn LifecycleController>>,
    /// The plugin-download size cap, in bytes (`FERROFIN_MAX_PLUGIN_DOWNLOAD_MB`).
    max_download_bytes: u64,
    /// The server configuration — the **single** store for the package
    /// repositories, exactly as upstream keeps them:
    /// `PackageController.GetRepositories` returns
    /// `Configuration.PluginRepositories`, `SetRepositories` writes it and calls
    /// `SaveConfiguration()`, and `InstallationManager.GetAvailablePackages`
    /// iterates the same array. One field, three consumers.
    ///
    /// `None` only at the unit-test seam (and the web-transformation helper),
    /// where the manager falls back to the legacy private
    /// `PersistedState::repositories`; the composition root always wires this, so
    /// a live server has exactly one store.
    config: Option<Arc<dyn ServerConfigurationManager>>,
    /// The application version compared against a manifest version's
    /// `targetAbi` (`_applicationHost.ApplicationVersion` in
    /// `InstallationManager.GetPackages`). Set by the composition root from the
    /// same constant `/System/Info` reports.
    application_version: String,
    /// Runs the one-shot `state.json` → `ServerConfiguration` repository
    /// migration at most once, on first use.
    legacy_repositories_migrated: tokio::sync::OnceCell<()>,
    /// Where a saved configuration is announced (`BasePlugin`'s
    /// `ConfigurationChanged`), as the in-process
    /// [`PLUGIN_CONFIGURATION_CHANGED`] event.
    events: Option<Arc<dyn ferrofin_traits::events::EventManager>>,
    /// Runtime-loaded plugins uninstalled since the boot. `DeletePlugin`
    /// takes a plugin out of `_plugins`; the registry is fixed after
    /// construction, so these ids are skipped by every lookup instead, which
    /// also stops the host running them until the restart.
    removed: Mutex<HashSet<Uuid>>,
    /// Read-locked over each write to a plugin's files
    /// ([`PluginManager::hold_plugin_files`]); an uninstall write-locks it to
    /// add to `removed`, so afterwards every write is done or refused.
    file_writes: RwLock<()>,
    /// The plugins an enable turned on since the boot, which `GET /Plugins`
    /// reports as `Restart`: upstream's memory-only `LocalPlugin.RestartRequired`.
    restart_required: Mutex<HashSet<Uuid>>,
    /// The record of the items the "Plugin media analysis" pass offered to
    /// each analyzer plugin; an uninstall forgets the plugin's, as it removes
    /// the plugin's state file. `None` only at the unit-test seam.
    offered_items: Option<Arc<dyn ferrofin_traits::plugins::PluginOfferedItemStore>>,
    /// The packages installed since the boot (`_completedInstallationsInternal`),
    /// reported by [`PluginManager::completed_installations`].
    completed: Mutex<Vec<InstallationInfo>>,
    /// The running installs a cancel can stop, by package id, in the order
    /// they started (`_currentInstallations`). One whose receiver is closed or
    /// gone can no longer be cancelled; the next install or cancel drops it.
    current: Mutex<Vec<(Uuid, tokio::sync::oneshot::Sender<()>)>>,
    /// The `(plugin, setting)` pairs whose stored fraction a read has rounded
    /// and warned about since the boot ([`round_stored_fractions`]): a read
    /// runs per request (the skip button's), so each warns once.
    rounded_warned: Mutex<HashSet<(Uuid, String)>>,
}

pub use ferrofin_traits::events::PLUGIN_CONFIGURATION_CHANGED;

impl std::fmt::Debug for FerrofinPluginManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinPluginManager")
            .field("plugins", &self.plugins.len())
            .field("plugins_dir", &self.plugins_dir)
            .field("installer_armed", &self.validator.is_some())
            .finish_non_exhaustive()
    }
}

impl FerrofinPluginManager {
    /// Creates a manager over `plugins`, rooting persisted state at `plugins_dir`.
    ///
    /// Loads `{plugins_dir}/state.json` if present; a missing, unreadable or
    /// corrupt file starts from empty state (every plugin at its descriptor
    /// default). One that exists but cannot be loaded is logged and kept as
    /// `state.json.corrupt`, since the next save would overwrite the enabled
    /// overrides and install ledger it holds.
    #[must_use]
    pub fn new(mut plugins: Vec<RegisteredPlugin>, plugins_dir: PathBuf) -> Self {
        // `LocalPlugin.GetPluginInfo` reports `HasImage` from the manifest's
        // `ImagePath`, the image a repository install or catalog fetch stored
        // (`PopulateManifest`): a runtime-loaded plugin's is in its directory.
        for plugin in plugins
            .iter_mut()
            .filter(|plugin| plugin.artifact.is_some() && plugin.image.is_none())
        {
            plugin.image = stored_plugin_image(&plugins_dir.join(plugin.descriptor.id.to_string()));
            plugin.descriptor.has_image = plugin.image.is_some();
        }
        let path = plugins_dir.join("state.json");
        let state = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => PersistedState::default(),
            read => read
                .map_err(|e| e.to_string())
                .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
                .unwrap_or_else(|error| {
                    let aside = plugins_dir.join("state.json.corrupt");
                    let keep_error = std::fs::rename(&path, &aside).err().map(|e| e.to_string());
                    tracing::error!(
                        path = %path.display(),
                        error,
                        kept_as = %aside.display(),
                        keep_error = ?keep_error,
                        "plugin state file cannot be loaded; starting from defaults"
                    );
                    PersistedState::default()
                }),
        };
        Self {
            plugins,
            plugins_dir,
            state: Mutex::new(state),
            wasm_plugins_dir: None,
            validator: None,
            lifecycle: None,
            max_download_bytes: u64::from(DEFAULT_PLUGIN_DOWNLOAD_MB) * 1024 * 1024,
            config: None,
            application_version: DEFAULT_APPLICATION_VERSION.to_owned(),
            legacy_repositories_migrated: tokio::sync::OnceCell::new(),
            events: None,
            removed: Mutex::default(),
            file_writes: RwLock::default(),
            restart_required: Mutex::default(),
            offered_items: None,
            completed: Mutex::default(),
            current: Mutex::default(),
            rounded_warned: Mutex::default(),
        }
    }

    /// Attaches the record of the items the "Plugin media analysis" pass
    /// offered to each plugin, so an uninstall forgets the plugin's and the
    /// plugin installed again is offered the whole library. Called once by the
    /// composition root.
    #[must_use]
    pub fn with_offered_items(
        mut self,
        offered_items: Arc<dyn ferrofin_traits::plugins::PluginOfferedItemStore>,
    ) -> Self {
        self.offered_items = Some(offered_items);
        self
    }

    /// Announces configuration saves on `events` (see
    /// [`PLUGIN_CONFIGURATION_CHANGED`]). Called once by the composition root.
    #[must_use]
    pub fn with_events(mut self, events: Arc<dyn ferrofin_traits::events::EventManager>) -> Self {
        self.events = Some(events);
        self
    }

    /// Attaches the server configuration — the store the package repositories
    /// actually live in. Called once by the composition root.
    #[must_use]
    pub fn with_configuration(mut self, config: Arc<dyn ServerConfigurationManager>) -> Self {
        self.config = Some(config);
        self
    }

    /// Sets the application version used for the `targetAbi` compatibility
    /// filter. Called once by the composition root with the same version
    /// `/System/Info` reports; defaults to `DEFAULT_APPLICATION_VERSION`.
    #[must_use]
    pub fn with_application_version(mut self, version: impl Into<String>) -> Self {
        self.application_version = version.into();
        self
    }

    /// Arms runtime installation: the staging directory the WASM host loads
    /// from, the artifact validator, and the lifecycle handle used to flag
    /// restart-required. Without this, `install_package` rejects.
    #[must_use]
    pub fn with_installer(
        mut self,
        wasm_plugins_dir: PathBuf,
        validator: Arc<dyn PluginArtifactValidator>,
        lifecycle: Arc<dyn LifecycleController>,
    ) -> Self {
        self.wasm_plugins_dir = Some(wasm_plugins_dir);
        self.validator = Some(validator);
        self.lifecycle = Some(lifecycle);
        self
    }

    /// Overrides the plugin-download size cap, in MiB. `None`/zero keeps the
    /// default (`DEFAULT_PLUGIN_DOWNLOAD_MB`).
    #[must_use]
    pub fn with_download_cap_mb(mut self, mb: Option<u32>) -> Self {
        if let Some(mb) = mb.filter(|mb| *mb > 0) {
            self.max_download_bytes = u64::from(mb) * 1024 * 1024;
        }
        self
    }

    /// Port of the first loop of `PluginManager.LoadAssemblies`, run before
    /// the WASM host loads `wasm_plugins_dir`: deletes each file an uninstall
    /// marked for deletion in `{plugins_dir}/state.json` (`PluginStatus.Deleted`)
    /// and forgets the ones gone. Returns those it still cannot delete, which
    /// stay marked so every start tries again, and which the host must not
    /// load ("It will not be loaded, if unable to do so"). Only a marked
    /// `*.wasm` file name in that directory is ever deleted. A missing or unreadable
    /// `state.json` deletes nothing ([`Self::new`] reports an unreadable one).
    #[must_use]
    pub fn delete_plugins_marked_deleted(
        plugins_dir: &Path,
        wasm_plugins_dir: &Path,
    ) -> Vec<PathBuf> {
        let Some(mut state) = std::fs::read(plugins_dir.join("state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PersistedState>(&bytes).ok())
        else {
            return Vec::new();
        };
        let marked = state.delete_on_startup.len();
        let mut kept = Vec::new();
        state.delete_on_startup.retain(|name| {
            let path = Path::new(name);
            if path.file_name() != Some(name.as_os_str())
                || path.extension().is_none_or(|extension| extension != "wasm")
            {
                tracing::warn!(
                    name = %path.display(),
                    "ignoring a plugin deletion mark that is not a .wasm file name in the plugins directory"
                );
                return false;
            }
            let file = wasm_plugins_dir.join(name);
            match std::fs::remove_file(&file) {
                Ok(()) => {
                    tracing::info!(
                        path = %file.display(),
                        "deleted the plugin file an uninstall marked for deletion"
                    );
                    false
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => {
                    tracing::warn!(
                        path = %file.display(),
                        %error,
                        "unable to delete the plugin file marked for deletion; it is not loaded"
                    );
                    kept.push(file);
                    true
                }
            }
        });
        if state.delete_on_startup.len() != marked
            && let Err(error) = Self::write_state(plugins_dir, &state)
        {
            tracing::warn!(
                %error,
                "could not save the plugin state after deleting the plugin files marked for deletion; the next start looks for them again"
            );
        }
        kept
    }

    /// Moves what `plugins_dir` stores for a compiled-in plugin under the id
    /// `from` it had before to its id `to`: its directory (configuration,
    /// private data, image) and its enabled flag in `state.json`. Run at boot,
    /// before [`Self::new`] reads them.
    ///
    /// The previous version, serving beside this one during a rolling update,
    /// keeps reading `from`, so this copies: a boot that finds `from` and no
    /// `to` copies the directory whole (into `{to}.partial`, renamed once
    /// complete, so an interrupted copy is made again) and the flag; a later
    /// boot that finds both copies what only `from` holds (a `to` something
    /// else made after a failed copy, or a file deleted from `to` since) and
    /// removes `from`'s, and its flag once the directory is gone. What `to`
    /// holds is never replaced. A failure is logged and the server starts.
    ///
    /// Returns whether `to` holds all `from` held, or there was nothing to
    /// copy: until then nothing else may write `to`'s configuration, which a
    /// later boot would keep over `from`'s.
    #[must_use]
    pub fn move_plugin_state(plugins_dir: &Path, from: Uuid, to: Uuid) -> bool {
        let (old, new) = (
            plugins_dir.join(from.to_string()),
            plugins_dir.join(to.to_string()),
        );
        let moved = match (old.try_exists(), new.try_exists()) {
            (Ok(false), _) => true,
            (Ok(true), Ok(true)) => match copy_missing(&old, &new) {
                Ok(()) => {
                    match std::fs::remove_dir_all(&old) {
                        Ok(()) => tracing::info!(
                            path = %old.display(),
                            "removed the plugin settings left under its previous id"
                        ),
                        Err(error) => tracing::warn!(
                            path = %old.display(),
                            %error,
                            "could not remove the plugin settings left under its previous id; the next start tries again"
                        ),
                    }
                    true
                }
                Err(error) => {
                    tracing::warn!(
                        from = %old.display(),
                        to = %new.display(),
                        %error,
                        "could not copy the plugin settings to the plugin's new id; the next start tries again"
                    );
                    false
                }
            },
            (Ok(true), Ok(false)) => {
                let partial = plugins_dir.join(format!("{to}.partial"));
                let copied = match std::fs::remove_dir_all(&partial) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                    _ => {
                        copy_missing(&old, &partial).and_then(|()| std::fs::rename(&partial, &new))
                    }
                };
                match copied {
                    Ok(()) => tracing::info!(
                        from = %old.display(),
                        to = %new.display(),
                        "copied the plugin settings to the plugin's new id"
                    ),
                    Err(ref error) => tracing::warn!(
                        from = %old.display(),
                        to = %new.display(),
                        %error,
                        "could not copy the plugin settings to the plugin's new id; it starts at its defaults and the next start tries again"
                    ),
                }
                copied.is_ok()
            }
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(
                    from = %old.display(),
                    to = %new.display(),
                    %error,
                    "could not check the plugin settings under its previous id; the next start tries again"
                );
                false
            }
        };
        let Some(mut state) = std::fs::read(plugins_dir.join("state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PersistedState>(&bytes).ok())
        else {
            return moved;
        };
        // The previous version saves `state.json` from its own copy, which can
        // drop `to`'s key: the next start copies it again.
        let old_gone = old.try_exists().is_ok_and(|exists| !exists);
        let (from, to) = (from.to_string(), to.to_string());
        match (
            state.enabled.get(&from).copied(),
            state.enabled.contains_key(&to),
        ) {
            (Some(enabled), false) => state.enabled.insert(to, enabled),
            (Some(_), true) if old_gone => state.enabled.remove(&from),
            _ => return moved,
        };
        if let Err(error) = Self::write_state(plugins_dir, &state) {
            tracing::warn!(
                %error,
                "could not save the plugin's enabled flag under its new id; the next start tries again"
            );
        }
        moved
    }

    /// A manager with no plugins — the null shape used before any plugin is wired.
    #[must_use]
    pub fn empty(plugins_dir: PathBuf) -> Self {
        Self::new(Vec::new(), plugins_dir)
    }

    /// Whether a catalog version may be offered for the plugin contract it was
    /// built for: one this server does not speak is left out, as one built for
    /// a newer server is. A `targetAbi` that names no plugin contract is
    /// [`abi_is_compatible`]'s to judge.
    fn runs_plugin_abi(&self, target_abi: Option<&str>) -> bool {
        let Some(validator) = &self.validator else {
            return true;
        };
        target_abi.is_none_or(|abi| !abi.starts_with("ferrofin:plugin@"))
            || abi_rank(validator.supported_abis(), target_abi).is_some()
    }

    /// Looks up a registered plugin by id; an uninstalled one is gone.
    fn find(&self, id: Uuid) -> Option<&RegisteredPlugin> {
        if self.is_removed(id) {
            return None;
        }
        self.plugins.iter().find(|p| p.descriptor.id == id)
    }

    /// The registered plugin when it runs here: upstream's `plugin?.Instance`,
    /// which a `NotSupported` plugin has none of.
    fn find_instance(&self, id: Uuid) -> Option<&RegisteredPlugin> {
        self.find(id)
            .filter(|plugin| !plugin.descriptor.not_supported)
    }

    /// Port of `PackageController.IsBundledPlugin` (Jellyfin 12.0): whether a
    /// non-empty `assembly_guid`, else `name` (`OrdinalIgnoreCase`), names a
    /// plugin bundled with the server, one reporting `CanUninstall: false`
    /// (the in-tree providers). No repository publishes one, so querying them
    /// "can only ever fail, and does so slowly". A compiled-in extension
    /// reports `true` ([`RegisteredPlugin::new`]) and is not bundled.
    fn is_bundled_plugin(&self, name: Option<&str>, assembly_guid: Option<Uuid>) -> bool {
        let plugin = match assembly_guid.filter(|id| !id.is_nil()) {
            Some(id) => self.find(id),
            None => name.and_then(|name| {
                self.live_plugins()
                    .find(|p| equals_ordinal_ignore_case(&p.descriptor.name, name))
            }),
        };
        plugin.is_some_and(|p| !p.descriptor.can_uninstall)
    }

    /// The registered plugins minus the ones uninstalled since the boot.
    fn live_plugins(&self) -> impl Iterator<Item = &RegisteredPlugin> {
        let removed = self
            .removed
            .lock()
            .expect("plugin removal lock poisoned")
            .clone();
        self.plugins
            .iter()
            .filter(move |plugin| !removed.contains(&plugin.descriptor.id))
    }

    /// Whether the plugin was uninstalled since the boot.
    fn is_removed(&self, id: Uuid) -> bool {
        self.removed
            .lock()
            .expect("plugin removal lock poisoned")
            .contains(&id)
    }

    /// A plugin's effective enabled flag: the persisted override when the
    /// admin has toggled it, else the descriptor default.
    fn effective_enabled(state: &PersistedState, plugin: &RegisteredPlugin) -> bool {
        state
            .enabled
            .get(&plugin.descriptor.id.to_string())
            .copied()
            .unwrap_or(plugin.descriptor.enabled)
    }

    /// The state-directory path — a test seam (`state.json` assertions).
    #[doc(hidden)]
    #[must_use]
    pub fn plugins_dir_for_test(&self) -> &std::path::Path {
        &self.plugins_dir
    }

    /// The path to a plugin's config file.
    fn config_path(&self, id: Uuid) -> PathBuf {
        self.plugins_dir.join(id.to_string()).join("config.json")
    }

    /// The path to a plugin's private data, beside its config file: no route
    /// serves it (`PluginManager::get_plugin_private_data`).
    fn private_data_path(&self, id: Uuid) -> PathBuf {
        self.plugins_dir.join(id.to_string()).join("private.json")
    }

    /// Writes `bytes` to `path` atomically, creating parents: a uniquely
    /// named, synced temp file renamed over it, so two writers of one path
    /// never share a temp file.
    fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> Result<(), ServiceError> {
        ferrofin_util::file_helper::atomic_write(path, bytes)
            .map_err(|e| ServiceError::backend(format!("write {}: {e}", path.display())))
    }

    /// [`Self::atomic_write`] to a file of the plugin `id`, which is not
    /// found once uninstalled.
    fn write_plugin_file(&self, id: Uuid, path: &Path, bytes: &[u8]) -> Result<(), ServiceError> {
        let _hold = self
            .hold_plugin_files(id)
            .ok_or_else(|| ServiceError::not_found(format!("plugin {id}")))?;
        Self::atomic_write(path, bytes)
    }

    /// Persists the in-memory state to `state.json`. Called with the state
    /// lock held, so writes land in the order the state changed and an older
    /// snapshot never replaces a newer one.
    fn persist(&self, state: &PersistedState) -> Result<(), ServiceError> {
        Self::write_state(&self.plugins_dir, state)
    }

    /// Writes `state` to `{plugins_dir}/state.json`.
    fn write_state(plugins_dir: &Path, state: &PersistedState) -> Result<(), ServiceError> {
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| ServiceError::backend(format!("serialize plugin state: {e}")))?;
        Self::atomic_write(&plugins_dir.join("state.json"), &bytes)
    }

    /// `RemovePlugin`'s fallback when `DeletePlugin` fails: marks each of
    /// `files` in `state.json` for deletion at the next start
    /// (`ChangePluginState(plugin, PluginStatus.Deleted)`), logging it as
    /// upstream's "Unable to delete {Path}, so marking as deleteOnStartup."
    /// does. A file outside `wasm_dir` or a mark that cannot be saved is the
    /// uninstall's error, as `SaveManifest`'s failed write is upstream, and
    /// then nothing is marked.
    fn mark_deleted_on_startup(
        &self,
        id: Uuid,
        wasm_dir: &Path,
        files: &[(&Path, std::io::Error)],
    ) -> Result<(), ServiceError> {
        let Some((first, first_error)) = files.first() else {
            return Ok(());
        };
        let removing = format!("removing {}: {first_error}", first.display());
        let mut names = Vec::with_capacity(files.len());
        for (path, error) in files {
            match path.file_name() {
                Some(name) if path.parent() == Some(wasm_dir) => names.push(name.to_os_string()),
                _ => {
                    return Err(ServiceError::backend(format!(
                        "removing {}: {error}",
                        path.display()
                    )));
                }
            }
        }
        let mut state = self.state.lock().expect("plugin state lock poisoned");
        let added: Vec<OsString> = names
            .into_iter()
            .filter(|name| state.delete_on_startup.insert(name.clone()))
            .collect();
        if let Err(error) = self.persist(&state) {
            for name in &added {
                state.delete_on_startup.remove(name);
            }
            return Err(ServiceError::backend(format!(
                "{removing}; marking it for deletion at the next start: {error}"
            )));
        }
        drop(state);
        for (path, error) in files {
            tracing::warn!(
                plugin = %id,
                path = %path.display(),
                %error,
                "unable to delete the plugin file, so marking it for deletion at the next start"
            );
        }
        Ok(())
    }

    /// Forgets the deletion mark on the file `name` in the WASM plugins
    /// directory, which an install has just written again. A mark that cannot
    /// be forgotten is the install's error: the next start would delete it.
    fn unmark_deleted_on_startup(&self, name: &OsStr) -> Result<(), ServiceError> {
        let mut state = self.state.lock().expect("plugin state lock poisoned");
        if !state.delete_on_startup.remove(name) {
            return Ok(());
        }
        self.persist(&state).inspect_err(|_| {
            state.delete_on_startup.insert(name.to_os_string());
        })
    }

    /// Refuses an install of `version` when it was installed before with
    /// different bytes — a published version is immutable (see the
    /// `installed_digests` field docs).
    fn refuse_mutated_version(
        &self,
        guid: Uuid,
        name: &str,
        version: &str,
        digest: &str,
    ) -> Result<(), ServiceError> {
        let state = self.state.lock().expect("plugin state lock poisoned");
        if let Some(previous) = state
            .installed_digests
            .get(&guid.to_string())
            .and_then(|versions| versions.get(version))
            && !previous.eq_ignore_ascii_case(digest)
        {
            return Err(ServiceError::invalid_input(format!(
                "artifact for {name} v{version} differs from the one previously installed \
                 (sha256 {previous} != {digest}); a published version is immutable — refusing"
            )));
        }
        Ok(())
    }

    /// Warns when an upgrade's declared egress GROWS beyond what was
    /// recorded at the previous install (see `installed_egress` docs).
    fn warn_on_egress_growth(&self, guid: Uuid, version: &str, declared: &[String]) {
        let state = self.state.lock().expect("plugin state lock poisoned");
        if let Some(previous) = state.installed_egress.get(&guid.to_string()) {
            let grown: Vec<&String> = declared.iter().filter(|h| !previous.contains(h)).collect();
            if !grown.is_empty() {
                tracing::warn!(
                    plugin = %guid,
                    version,
                    added = ?grown,
                    "plugin upgrade DECLARES NEW egress destinations — its \
                     network reach grew; review before trusting"
                );
            }
        }
    }

    /// The running installs, without those that ended.
    fn current_installations(
        &self,
    ) -> std::sync::MutexGuard<'_, Vec<(Uuid, tokio::sync::oneshot::Sender<()>)>> {
        let mut current = self
            .current
            .lock()
            .expect("current installations lock poisoned");
        current.retain(|(_, cancel)| !cancel.is_closed());
        current
    }

    /// Lets [`cancel_installation`](PluginManager::cancel_installation) stop
    /// the install of `package_id` that is starting: the receiver resolves
    /// when it does, and dropping or closing it ends the tracking.
    fn track_installation(&self, package_id: Uuid) -> tokio::sync::oneshot::Receiver<()> {
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        self.current_installations().push((package_id, cancel));
        cancelled
    }

    /// Steps 3 to 5 of an install, all that a cancel can stop: downloads
    /// `chosen`'s artifact and proves it is the plugin the catalog lists.
    /// Returns it with its sha256 and what it says about itself.
    async fn fetch_artifact(
        &self,
        validator: &dyn PluginArtifactValidator,
        package: &PackageInfo,
        name: &str,
        chosen: &VersionInfo,
        source_url: &str,
    ) -> Result<(Vec<u8>, String, ValidatedArtifact), ServiceError> {
        // 3–4. Download (HTTPS required, size-capped) and verify integrity.
        // The http-loopback exemption is granted only when *this version's
        // own repository* is loopback (a dev rig) — `repository_url` is
        // stamped by `list_packages` from the repo actually fetched, so a
        // remote manifest can neither claim it nor ride a loopback repo
        // configured alongside it. See `require_https`.
        let loopback_ok = is_loopback_url(&chosen.repository_url);
        let bytes = download_and_verify(
            source_url,
            name,
            chosen,
            loopback_ok,
            self.max_download_bytes,
            PACKAGE_DOWNLOAD_TIMEOUT,
        )
        .await?;

        // 4b. A published version is immutable: if this guid+version was
        //     installed before, the artifact must be byte-identical, so a
        //     compromised repository cannot silently swap the code under a
        //     version the admin already vetted.
        let digest = sha256_hex(&bytes);
        self.refuse_mutated_version(package.id, name, &chosen.version, &digest)?;

        // 5. Validate the artifact is a real plugin component and that its
        //    self-reported id matches the catalog guid (otherwise enable/
        //    disable/uninstall would target a different identity than the
        //    loader registers on boot).
        let artifact = validator.validate(&bytes).await?;
        if artifact.id != package.id {
            return Err(ServiceError::invalid_input(format!(
                "artifact reports plugin id {}, catalog says {} — refusing",
                artifact.id, package.id
            )));
        }
        Ok((bytes, digest, artifact))
    }

    /// Logs and publishes a cancelled install
    /// (`PluginInstallationCancelledEventArgs`).
    async fn announce_cancelled(&self, installation: &InstallationInfo) {
        tracing::info!(
            package = installation.name,
            version = installation.version,
            plugin = %installation.id,
            "package installation cancelled"
        );
        let Some(events) = &self.events else { return };
        let Ok(payload) = serde_json::to_string(installation) else {
            return;
        };
        if let Err(error) = events
            .publish(PLUGIN_INSTALLATION_CANCELLED, &payload)
            .await
        {
            tracing::debug!(%error, plugin = %installation.id, "cancelled installation not announced");
        }
    }

    /// Writes the downloaded plugin `id` where the next start loads it from,
    /// and answers which event announces that. Upgrades are the same filename
    /// → overwrite. Known v1 edge: a manually-copied duplicate under another
    /// filename would win or lose the boot-time duplicate-id skip
    /// alphabetically.
    fn stage_artifact(
        &self,
        id: Uuid,
        wasm_dir: &Path,
        bytes: &[u8],
    ) -> Result<&'static str, ServiceError> {
        std::fs::create_dir_all(wasm_dir)
            .map_err(|e| ServiceError::backend(format!("create {}: {e}", wasm_dir.display())))?;
        let file = format!("{id}.wasm");
        let path = wasm_dir.join(&file);
        let event = if self.find(id).is_some() || path.exists() {
            PLUGIN_UPDATED
        } else {
            PLUGIN_INSTALLED
        };
        Self::atomic_write(&path, bytes)?;
        // Live again, as `PopulateManifest` writes the new status over `Deleted`.
        self.unmark_deleted_on_startup(file.as_ref())?;
        Ok(event)
    }

    /// What the plugin `id` is called and its version: as this run installed
    /// it, waiting for the restart, or else as loaded.
    fn name_and_version(&self, id: Uuid) -> (Option<String>, Option<String>) {
        let completed = self
            .completed
            .lock()
            .expect("completed installations lock poisoned");
        if let Some(installed) = completed.iter().rev().find(|package| package.id == id) {
            return (installed.name.clone(), installed.version.clone());
        }
        let loaded = self.find(id).map(|plugin| &plugin.descriptor);
        (
            loaded.map(|plugin| plugin.name.clone()),
            loaded.map(|plugin| plugin.version.clone()),
        )
    }

    /// Publishes `event`, one of the plugin events of
    /// [`ferrofin_traits::events`], for the plugin `id`.
    async fn announce_plugin(
        &self,
        event: &str,
        id: Uuid,
        name: Option<&str>,
        version: Option<&str>,
    ) {
        if let Some(events) = &self.events {
            let payload = serde_json::json!({ "PluginId": id, "Name": name, "Version": version });
            let _ = events.publish(event, &payload.to_string()).await;
        }
    }

    /// Records an installed plugin's declared egress (best-effort persist).
    fn record_installed_egress(&self, guid: Uuid, declared: Vec<String>) {
        let mut state = self.state.lock().expect("plugin state lock poisoned");
        state.installed_egress.insert(guid.to_string(), declared);
        if let Err(error) = self.persist(&state) {
            tracing::warn!(
                plugin = %guid,
                %error,
                "could not save the plugin's declared egress; after a restart, an upgrade's new egress goes unwarned"
            );
        }
    }

    /// Records an installed artifact's digest (best-effort persist — the
    /// staged artifact is the load-bearing outcome).
    fn record_installed_digest(&self, guid: Uuid, version: &str, digest: String) {
        let mut state = self.state.lock().expect("plugin state lock poisoned");
        state
            .installed_digests
            .entry(guid.to_string())
            .or_default()
            .insert(version.to_owned(), digest);
        if let Err(error) = self.persist(&state) {
            tracing::warn!(
                plugin = %guid,
                version,
                %error,
                "could not save the installed artifact's digest; after a restart, different bytes for this version are not refused"
            );
        }
    }

    /// Flips a plugin's enabled flag, persisting the change, and records an
    /// enable that turned the plugin on in `restart_required`.
    fn set_enabled(&self, id: Uuid, enabled: bool) -> Result<(), ServiceError> {
        let Some(plugin) = self.find(id) else {
            return Err(ServiceError::not_found(format!("plugin {id}")));
        };
        let mut state = self.state.lock().expect("plugin state lock poisoned");
        let was_enabled = Self::effective_enabled(&state, plugin);
        state.enabled.insert(id.to_string(), enabled);
        // Beside the in-memory flag, which a failed save below keeps too.
        // jellyfin-web shows the switch on after an enable only for `Restart`
        // (gl-2069); a disable is reported as it is, `Disabled`.
        {
            let mut restart_required = self
                .restart_required
                .lock()
                .expect("restart-required lock poisoned");
            if enabled && !was_enabled {
                restart_required.insert(id);
            } else if !enabled {
                restart_required.remove(&id);
            }
        }
        self.persist(&state)
    }

    /// The image half of `PluginManager.PopulateManifest`: fetches
    /// `image_url` into the plugin's own directory unless an image is already
    /// there (`ImageExists`), so the catalog fetched on every dashboard visit
    /// downloads only a missing one. A failure only costs the image, as
    /// upstream's `DownloadImage` then records no path; the caller logs it.
    async fn store_image(
        &self,
        id: Uuid,
        image_url: Option<&str>,
        loopback_ok: bool,
    ) -> Result<(), ServiceError> {
        let Some(url) = image_url.filter(|url| !url.is_empty()) else {
            return Ok(());
        };
        let dir = self.plugins_dir.join(id.to_string());
        if stored_image(&dir).is_some() {
            return Ok(());
        }
        Self::download_image(&dir, url, loopback_ok)
            .await
            .map_err(|error| {
                let url = ferrofin_util::source_url::redact_url(url);
                ServiceError::backend(format!("{error} from {url}"))
            })
    }

    /// `PopulateManifest` into the fresh folder an install extracts each
    /// version into: the image the version installed before left goes, and
    /// `package`'s is fetched. Its http-loopback exemption needs every
    /// repository listing the package to be loopback, since the `imageUrl` is
    /// the first one's.
    async fn replace_image(&self, package: &PackageInfo) {
        if let Some(previous) = stored_image(&self.plugins_dir.join(package.id.to_string()))
            && let Err(error) = std::fs::remove_file(&previous)
        {
            tracing::warn!(
                plugin = %package.id,
                path = %previous.display(),
                %error,
                "could not remove the image of the version installed before; it stays"
            );
        }
        let loopback_ok = !package.versions.is_empty()
            && package
                .versions
                .iter()
                .all(|v| is_loopback_url(&v.repository_url));
        if let Err(error) = self
            .store_image(package.id, package.image_url.as_deref(), loopback_ok)
            .await
        {
            tracing::warn!(
                plugin = %package.id,
                %error,
                "could not download the plugin's image; it has none until a catalog fetch after the restart gets it"
            );
        }
    }

    /// `GetAvailablePackages`' populate step for one repository's `package`:
    /// the manifest of an installed plugin whose id and version the
    /// repository lists is populated before the versions are filtered, and
    /// for a runtime plugin (`installed`: each one's id and version) that is
    /// its image. Every dashboard visit fetches the catalog and tries a
    /// failed one again, as upstream does, so a failure is logged at `debug`.
    async fn populate_image(
        &self,
        package: &PackageInfo,
        installed: &[(Uuid, String)],
        repository_url: &str,
    ) {
        let listed = installed.iter().any(|(id, version)| {
            *id == package.id
                && package
                    .versions
                    .iter()
                    .any(|v| same_version(&v.version_number, version))
        });
        if !listed {
            return;
        }
        let loopback_ok = is_loopback_url(repository_url);
        if let Err(error) = self
            .store_image(package.id, package.image_url.as_deref(), loopback_ok)
            .await
        {
            tracing::debug!(plugin = %package.id, %error, "plugin image not downloaded");
        }
    }

    /// Downloads a plugin's image from `url` into `dir`: over https, as every
    /// plugin download ([`require_https`]; the image client never follows
    /// https to http), and as artwork is downloaded
    /// ([`ferrofin_providers::download_artwork`]: no private address, no body
    /// over `image_download_max_mb`, nothing that is not an image), then
    /// written to a temporary file renamed into place, as `DownloadImage`
    /// does.
    async fn download_image(dir: &Path, url: &str, loopback_ok: bool) -> Result<(), ServiceError> {
        require_https(url, loopback_ok)
            .map_err(|_| ServiceError::invalid_input("not an https URL"))?;
        let image = ferrofin_providers::download_artwork(url)
            .await
            .map_err(|failure| {
                ServiceError::backend(match failure {
                    ferrofin_providers::ArtworkDownloadFailure::Skip => {
                        "no image there: missing, at a private address or over image_download_max_mb"
                    }
                    ferrofin_providers::ArtworkDownloadFailure::Stop => {
                        "the download failed or did not answer an image"
                    }
                })
            })?;
        Self::atomic_write(&dir.join(image_file_name(url)), &image.bytes)
    }
}

impl FerrofinPluginManager {
    /// Warns once per boot for each setting of the plugin `id` that a read
    /// has `rounded` ([`round_stored_fractions`]).
    fn warn_rounded(&self, id: Uuid, rounded: Vec<String>) {
        if rounded.is_empty() {
            return;
        }
        let mut warned = self
            .rounded_warned
            .lock()
            .expect("rounded settings lock poisoned");
        for setting in rounded {
            if warned.insert((id, setting.clone())) {
                tracing::warn!(
                    plugin_id = %id,
                    setting,
                    "a whole-number plugin setting holds a fraction (saved by v1.6.0 or v1.6.1); \
                     it is read rounded to the nearest whole number until the plugin's settings \
                     are saved again"
                );
            }
        }
    }

    /// The configured package repositories, read from the single store.
    ///
    /// Port of `PackageController.GetRepositories`
    /// (`_serverConfigurationManager.Configuration.PluginRepositories`). Falls
    /// back to the legacy private state only when no configuration manager is
    /// wired (the unit-test seam).
    async fn configured_repositories(&self) -> Result<Vec<RepositoryInfo>, ServiceError> {
        let Some(config) = &self.config else {
            let state = self.state.lock().expect("plugin state lock poisoned");
            return Ok(state.repositories.clone());
        };
        self.migrate_legacy_repositories(config.as_ref()).await?;
        Ok(config.configuration().await?.plugin_repositories.clone())
    }

    /// One-shot: folds any repository an admin configured on an older build
    /// (which wrote them to `{config_dir}/plugins/state.json`) into
    /// `ServerConfiguration.PluginRepositories`, then clears the legacy list.
    ///
    /// Without this, moving to the single store would silently drop a
    /// repository the admin had already added. Entries already present by URL
    /// are not duplicated.
    async fn migrate_legacy_repositories(
        &self,
        config: &dyn ServerConfigurationManager,
    ) -> Result<(), ServiceError> {
        self.legacy_repositories_migrated
            .get_or_try_init(|| async {
                let legacy = {
                    let mut state = self.state.lock().expect("plugin state lock poisoned");
                    std::mem::take(&mut state.repositories)
                };
                if legacy.is_empty() {
                    return Ok(());
                }
                config
                    .edit_configuration(Box::new(|configuration| {
                        let merged = &mut configuration.plugin_repositories;
                        for repo in legacy {
                            if !merged.iter().any(|existing| existing.url == repo.url) {
                                merged.push(repo);
                            }
                        }
                        tracing::info!(
                            count = merged.len(),
                            "migrated plugin repositories from state.json into the server configuration"
                        );
                        true
                    }))
                    .await?;
                let state = self.state.lock().expect("plugin state lock poisoned");
                self.persist(&state)
            })
            .await?;
        Ok(())
    }
}

/// Parses a .NET `System.Version` string (`Version.TryParse`): two to four
/// dot-separated non-negative integers. Components the string omits stay at
/// `absent`, and that value is the whole subtlety of this comparison — see
/// [`abi_is_compatible`].
///
/// Returns `None` for anything `Version.TryParse` would reject, which is what
/// makes upstream fall back to its `new Version(0, 0, 0, 1)` minimum.
fn parse_dotnet_version(value: &str, absent: i64) -> Option<[i64; 4]> {
    let parts: Vec<&str> = value.trim().split('.').collect();
    if parts.len() < 2 || parts.len() > 4 {
        return None;
    }
    let mut out = [absent; 4];
    for (slot, part) in out.iter_mut().zip(parts) {
        let parsed: i64 = part.parse().ok()?;
        if parsed < 0 {
            return None;
        }
        *slot = parsed;
    }
    Some(out)
}

/// Whether a manifest version built against `target_abi` may be offered to an
/// application at `application_version`.
///
/// Port of `InstallationManager.GetPackages`:
///
/// ```text
/// var minimumVersion = new Version(0, 0, 0, 1);
/// if (!Version.TryParse(ver.TargetAbi, out var targetAbi)) { targetAbi = minimumVersion; }
/// if (_applicationHost.ApplicationVersion >= targetAbi) { continue; }
/// entry.Versions.Remove(ver);
/// ```
///
/// Note the direction of the unparseable case: a missing or malformed
/// `targetAbi` becomes `0.0.0.1`, so the version is **kept**, not dropped.
fn abi_is_compatible(application_version: &str, target_abi: Option<&str>) -> bool {
    let minimum = [0_i64, 0, 0, 1];
    // `targetAbi` reaches C# through `Version.TryParse`, where a component the
    // string omits is -1 — that is how .NET orders `10.11` BELOW `10.11.0`.
    let target = target_abi
        .and_then(|abi| parse_dotnet_version(abi, -1))
        .unwrap_or(minimum);
    // The application version does NOT come from a string: it is
    // `typeof(ApplicationHost).Assembly.GetName().Version`, and an assembly
    // version always carries four components — `[assembly: AssemblyVersion("10.11.8")]`
    // (SharedVersion.cs, both trees) is `Version(10, 11, 8, 0)`, NOT
    // `Version(10, 11, 8, -1)`. Parsing the application version with the ABI's -1 rule
    // would leave the server one notch below itself and silently hide every
    // plugin built for the exact release it is — measured against the 10.11.8
    // oracle on the live repo.jellyfin.org manifest: 9 versions with `targetAbi`
    // 10.11.8.0 that Jellyfin lists and this filter had dropped.
    //
    // An unparseable application version cannot be compared; upstream always has
    // a real one, so treat it as compatible rather than emptying the catalogue.
    let Some(app) = parse_dotnet_version(application_version, 0) else {
        return true;
    };
    app >= target
}

/// Where a manifest version's `targetAbi` stands among the plugin ABIs this
/// server `supports` (newest first): higher is newer, `None` is one it cannot
/// run.
fn abi_rank(supported: &[&str], target_abi: Option<&str>) -> Option<usize> {
    let position = supported.iter().position(|abi| Some(*abi) == target_abi)?;
    Some(supported.len() - position)
}

/// Merges `incoming` into `existing`, both descending by version, keeping
/// `existing`'s entry on a tie.
///
/// Port of `InstallationManager.MergeSortedList`, which is how upstream folds a
/// second repository's listing of the same plugin guid into one catalogue entry
/// ("Where repositories have the same content, the details from the first is
/// taken"). Ferrofin previously pushed a duplicate entry per repository.
fn merge_sorted_versions(existing: &mut Vec<VersionInfo>, incoming: Vec<VersionInfo>) {
    let mut merged: Vec<VersionInfo> = Vec::with_capacity(existing.len() + incoming.len());
    let mut left = std::mem::take(existing).into_iter().peekable();
    let mut right = incoming.into_iter().peekable();
    loop {
        match (left.peek(), right.peek()) {
            (Some(l), Some(r)) => {
                if version_sort_key(&l.version) >= version_sort_key(&r.version) {
                    merged.push(left.next().expect("peeked"));
                } else {
                    merged.push(right.next().expect("peeked"));
                }
            }
            (Some(_), None) => merged.push(left.next().expect("peeked")),
            (None, Some(_)) => merged.push(right.next().expect("peeked")),
            (None, None) => break,
        }
    }
    *existing = merged;
}

/// `InstallationManager.FilterPackages` — the by-name / by-guid catalogue lookup.
///
/// ```text
/// if (!id.IsEmpty())          availablePackages = availablePackages.Where(x => x.Id.Equals(id));
/// else if (name is not null)  availablePackages = availablePackages.Where(x => x.Name.Equals(name, OrdinalIgnoreCase));
/// ```
///
/// The two are **alternatives**, not conjuncts, and the guid wins: a non-empty
/// guid selects on its own and the name is ignored entirely. An all-zeros guid
/// is `IsEmpty()`, so it falls through to the name branch.
fn filter_packages<'a>(
    packages: &'a [PackageInfo],
    name: Option<&str>,
    assembly_guid: Option<Uuid>,
) -> Option<&'a PackageInfo> {
    if let Some(id) = assembly_guid.filter(|g| !g.is_nil()) {
        return packages.iter().find(|p| p.id == id);
    }
    let name = name?;
    packages
        .iter()
        .find(|p| equals_ordinal_ignore_case(&p.name, name))
}

#[async_trait]
impl PluginManager for FerrofinPluginManager {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        let state = self.state.lock().expect("plugin state lock poisoned");
        Ok(self
            .live_plugins()
            .map(|p| {
                let mut d = p.descriptor.clone();
                d.enabled = Self::effective_enabled(&state, p);
                d
            })
            .collect())
    }

    async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        let Some(plugin) = self.find(id) else {
            return Ok(None);
        };
        let state = self.state.lock().expect("plugin state lock poisoned");
        let mut d = plugin.descriptor.clone();
        d.enabled = Self::effective_enabled(&state, plugin);
        Ok(Some(d))
    }

    async fn enable_plugin(&self, id: Uuid) -> Result<(), ServiceError> {
        self.set_enabled(id, true)
    }

    async fn disable_plugin(&self, id: Uuid) -> Result<(), ServiceError> {
        self.set_enabled(id, false)
    }

    fn restart_required(&self, id: Uuid) -> bool {
        self.restart_required
            .lock()
            .expect("restart-required lock poisoned")
            .contains(&id)
    }

    async fn remove_plugin(&self, id: Uuid) -> Result<(), ServiceError> {
        // A runtime-loaded WASM plugin is removed by the file it was loaded
        // from, whatever its name (a hand-dropped `myplugin.wasm` too); one an
        // install staged but no restart has loaded yet is `{id}.wasm`.
        if let Some(wasm_dir) = &self.wasm_plugins_dir {
            let loaded = self.find(id).and_then(|plugin| plugin.artifact.clone());
            let staged = Some(wasm_dir.join(format!("{id}.wasm"))).filter(|path| path.exists());
            if loaded.is_some() || staged.is_some() {
                let (name, version) = self.name_and_version(id);
                let mut undeletable = Vec::new();
                // A repository install, once loaded, is both: one attempt
                // and one warning for it.
                let staged_too = staged.iter().filter(|path| loaded.as_ref() != Some(*path));
                for artifact in loaded.iter().chain(staged_too) {
                    match std::fs::remove_file(artifact) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => undeletable.push((artifact.as_path(), e)),
                    }
                }
                // `RemovePlugin`: what `DeletePlugin` cannot delete is marked
                // `Deleted`, and the uninstall goes on.
                self.mark_deleted_on_startup(id, wasm_dir, &undeletable)?;
                // `DeletePlugin`'s `_plugins.Remove`: gone from every lookup,
                // so it no longer runs, until the restart that drops it. Its
                // guest can still be running: the lock waits for the file
                // writes in progress, and the later ones are refused.
                {
                    let _no_write = self
                        .file_writes
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    self.removed
                        .lock()
                        .expect("plugin removal lock poisoned")
                        .insert(id);
                }
                // Best-effort cleanup of the plugin's KV state, segment cache,
                // its directory (configuration, private data and image) and
                // enabled override; the artifact removal above is the
                // load-bearing part.
                let report = |path: &Path, removed: std::io::Result<()>| {
                    if let Err(error) = removed
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        tracing::warn!(
                            plugin = %id,
                            path = %path.display(),
                            %error,
                            "could not remove what the uninstalled plugin stored; installed again, it starts with it"
                        );
                    }
                };
                for file in ["state.json", "state.lock"] {
                    let path = wasm_dir.join(format!("{id}.{file}"));
                    report(&path, std::fs::remove_file(&path));
                }
                // The segment cache is the directory `CachedMediaSegmentProvider`
                // writes (`{item}.json` + `producer.json`), not a file.
                for path in [
                    wasm_dir.join(format!("{id}.segments")),
                    self.plugins_dir.join(id.to_string()),
                ] {
                    report(&path, std::fs::remove_dir_all(&path));
                }
                // The items the analysis pass offered it go with its state,
                // so the plugin installed again is offered the whole library.
                if let Some(offered_items) = &self.offered_items
                    && let Err(error) = offered_items.forget_plugin(id).await
                {
                    tracing::warn!(
                        plugin = %id,
                        %error,
                        "could not forget the items offered to the uninstalled plugin; installed again, it is offered only the items added since"
                    );
                }
                {
                    let mut state = self.state.lock().expect("plugin state lock poisoned");
                    state.enabled.remove(&id.to_string());
                    state.installed_egress.remove(&id.to_string());
                    if let Err(error) = self.persist(&state) {
                        tracing::warn!(
                            plugin = %id,
                            %error,
                            "could not save the plugin state after the uninstall; its enabled flag and egress record stay in state.json"
                        );
                    }
                }
                if let Some(lifecycle) = &self.lifecycle {
                    lifecycle.mark_restart_required();
                }
                tracing::info!(plugin = %id, "wasm plugin uninstalled; restart required");
                self.announce_plugin(PLUGIN_UNINSTALLED, id, name.as_deref(), version.as_deref())
                    .await;
                return Ok(());
            }
        }
        let Some(plugin) = self.find(id) else {
            return Err(ServiceError::not_found(format!("plugin {id}")));
        };
        // A plugin that reports `CanUninstall: false` is REFUSED IN SILENCE
        // upstream: `InstallationManager.UninstallPlugin` logs
        // "Attempt to delete non removable plugin {PluginName}, ignoring
        // request" and returns, while `PluginsController.UninstallPlugin` goes
        // on to answer `204` (v10.11.8 InstallationManager.cs +
        // PluginsController.cs:136-152). That is not a Jellyfin bug to skip:
        // every plugin compiled into Jellyfin's own server tree — the six
        // in-tree metadata providers Ferrofin now registers — takes this exact
        // path, so `DELETE /Plugins/{shared id}` is a `204` no-op on a stock
        // server and used to be a `400` here.
        if !plugin.descriptor.can_uninstall {
            tracing::warn!(
                plugin = %id,
                name = %plugin.descriptor.name,
                "attempt to delete non removable plugin, ignoring request"
            );
            return Ok(());
        }
        // Everything else compiled in reports `CanUninstall: true` only to
        // surface jellyfin-web's enable/disable toggle (see
        // `RegisteredPlugin::new`); there is still nothing to remove at
        // runtime, and saying so beats a `204` that removed nothing.
        Err(ServiceError::invalid_input(
            "compiled-in plugins cannot be uninstalled at runtime",
        ))
    }

    async fn available_plugin_updates(&self) -> Result<Vec<PluginUpdateInfo>, ServiceError> {
        // Port of `InstallationManager.GetAvailablePluginUpdates`: for every
        // installed plugin, the newest catalog version that is *compatible*,
        // strictly newer than the installed one, and not already staged.
        let (Some(wasm_dir), Some(validator)) = (&self.wasm_plugins_dir, &self.validator) else {
            // No installer armed: nothing here could be installed even if the
            // catalog offered it.
            return Ok(Vec::new());
        };
        // Narrow to the updatable plugins BEFORE touching the network: the
        // common deployment has only compiled-in extensions, and fetching every
        // repository at boot and every 24 h to produce an empty list is pure
        // cost.
        let completed = self.completed_installations();
        let updatable: Vec<PluginDescriptor> = self
            .list_plugins()
            .await?
            .into_iter()
            // Upstream skips a plugin whose manifest disables auto-update or
            // that is disabled. Ferrofin has no per-plugin auto-update flag —
            // its manifests belong to the repository, not the artifact — so
            // only the disabled gate applies; disabling the plugin (or the
            // repository) is the opt-out. See `docs/EXTENSIONS.md`.
            .filter(|plugin| plugin.enabled)
            // Upstream's `CompletedInstallations` check: what was installed
            // since the boot waits for the restart. The registry still has
            // the version before it, so an older build would look newer.
            .filter(|plugin| completed.iter().all(|done| done.id != plugin.id))
            // Only a runtime-installed (staged) WASM plugin can be replaced —
            // `install_package` refuses a compiled-in extension's id, so
            // offering it an "update" would only produce a failed install.
            .filter(|plugin| wasm_dir.join(format!("{}.wasm", plugin.id)).exists())
            .collect();
        if updatable.is_empty() {
            return Ok(Vec::new());
        }
        let catalog = self.list_packages().await?;
        let abis = validator.supported_abis();
        let installed_versions = {
            let state = self.state.lock().expect("plugin state lock poisoned");
            state.installed_digests.clone()
        };
        let mut updates = Vec::new();
        for plugin in updatable {
            let installed_key = version_sort_key(&plugin.version);
            // Nor is a version this data directory ever recorded: a plugin
            // that reports another version than its repository lists would be
            // downloaded again after every restart. One that cannot run may go
            // back to such a version: that ends once it runs.
            let staged = installed_versions.get(&plugin.id.to_string());
            // Every catalog entry for this id, not just the first: a package
            // listed by two repositories keeps both repositories' versions in
            // play, and the winner carries its own repository's URL so the
            // install resolves the same entry this decision was made on.
            let chosen = catalog
                .iter()
                .filter(|package| package.id == plugin.id)
                .flat_map(|package| {
                    package
                        .versions
                        .iter()
                        .map(move |version| (package.name.as_str(), version))
                })
                .filter(|(_, v)| abi_rank(abis, v.target_abi.as_deref()).is_some())
                // Releases only: a prerelease sorts above the release it
                // precedes, and staging `1.1.0-rc1` over `1.0.0` with nobody
                // watching is not what "keep my plugins current" means. The
                // admin can still install one by hand.
                .filter(|(_, v)| version_sort_key(&v.version).1)
                .filter(|(_, v)| version_sort_key(&v.version) > installed_key)
                .filter(|(_, v)| {
                    plugin.not_supported
                        || !staged.is_some_and(|versions| versions.contains_key(&v.version))
                })
                .max_by_key(|(_, v)| {
                    let abi = abi_rank(abis, v.target_abi.as_deref());
                    (version_sort_key(&v.version), abi)
                });
            if let Some((name, version)) = chosen {
                updates.push(PluginUpdateInfo {
                    id: plugin.id,
                    name: name.to_owned(),
                    installed_version: plugin.version.clone(),
                    version: version.version.clone(),
                    repository_url: Some(version.repository_url.clone()),
                });
            }
        }
        Ok(updates)
    }

    async fn install_package(
        &self,
        name: &str,
        assembly_guid: Option<Uuid>,
        version: Option<&str>,
        repository_url: Option<&str>,
    ) -> Result<(), ServiceError> {
        // `InstallPackage` answers `NotFound()` for a bundled plugin first.
        if self.is_bundled_plugin(Some(name), assembly_guid) {
            return Err(ServiceError::not_found(format!("package {name}")));
        }
        let (Some(wasm_dir), Some(validator)) = (&self.wasm_plugins_dir, &self.validator) else {
            return Err(ServiceError::invalid_input(
                "runtime plugin installation is not available on this server",
            ));
        };

        // 1. Resolve the package (guid beats name — names collide across
        //    repositories) and the version (pinned, else newest).
        let catalog = self.list_packages().await?;
        // EVERY catalog entry for this identity, not just the first. Since
        // `list_packages` merges same-guid packages across repositories
        // (`MergeSortedList`) this is normally one entry carrying every
        // repository's versions, each with its own `repositoryUrl` — but a
        // manifest that omits `guid` is matched by name instead, and those stay
        // separate. Scanning all of them keeps a version published only by the
        // second repository reachable, including one a caller pinned by
        // `version`/`repository_url`.
        let matching: Vec<&PackageInfo> = catalog
            .iter()
            .filter(|p| match assembly_guid {
                Some(guid) => p.id == guid,
                None => p.name.eq_ignore_ascii_case(name),
            })
            .collect();
        let package = *matching
            .first()
            .ok_or_else(|| ServiceError::not_found(format!("package {name}")))?;

        // A repository must not squat a compiled-in plugin's identity: the
        // registry knowing this id *without* a staged artifact means it
        // belongs to a compiled-in extension. (An installed WASM plugin is
        // registered after its activating restart too, but always has its
        // staged file — that case is a legitimate upgrade.)
        if self.find(package.id).is_some()
            && !wasm_dir.join(format!("{}.wasm", package.id)).exists()
        {
            return Err(ServiceError::invalid_input(format!(
                "plugin id {} belongs to a compiled-in extension — refusing",
                package.id
            )));
        }

        // The newest version this server can run; only when it can run none,
        // the newest there is, for the ABI gate below to name.
        let abis = validator.supported_abis();
        let chosen = matching
            .iter()
            .flat_map(|p| p.versions.iter())
            .filter(|v| repository_url.is_none_or(|r| v.repository_url == r))
            .filter(|v| version.is_none_or(|want| v.version == want))
            .max_by_key(|v| {
                let abi = abi_rank(abis, v.target_abi.as_deref());
                (abi.is_some(), version_sort_key(&v.version), abi)
            })
            .ok_or_else(|| {
                ServiceError::not_found(format!(
                    "package {name} has no matching version (version={version:?}, repository={repository_url:?})"
                ))
            })?;
        let source_url = chosen
            .source_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                ServiceError::invalid_input(format!(
                    "package {name} v{} declares no sourceUrl",
                    chosen.version
                ))
            })?;

        // 2. ABI gate: the manifest must target a plugin ABI of this server.
        if abi_rank(abis, chosen.target_abi.as_deref()).is_none() {
            return Err(ServiceError::invalid_input(format!(
                "package {name} v{} targets ABI {:?}, this server supports {}",
                chosen.version,
                chosen.target_abi,
                abis.join(", ")
            )));
        }

        // From here until the artifact proves valid, a cancel stops the install.
        let installation = installation_info(package, chosen, source_url);
        let mut cancelled = self.track_installation(package.id);

        let prepare = self.fetch_artifact(validator.as_ref(), package, name, chosen, source_url);
        let prepared = tokio::select! {
            biased;
            Ok(()) = &mut cancelled => None,
            prepared = prepare => Some(prepared?),
        };
        // `close` turns every later cancel into a no-op; `try_recv` then finds
        // the one that came as the artifact proved valid.
        cancelled.close();
        let Some((bytes, digest, artifact)) = prepared.filter(|_| cancelled.try_recv().is_err())
        else {
            self.announce_cancelled(&installation).await;
            return Err(ServiceError::Cancelled(format!(
                "installation of package {name} v{}",
                chosen.version
            )));
        };
        // Surface egress growth on upgrade: any newly-declared destination
        // is a change in what this plugin can reach.
        self.warn_on_egress_growth(package.id, &chosen.version, &artifact.declared_egress);

        // 6. Commit: atomic write into the WASM host's load directory.
        let event = self.stage_artifact(package.id, wasm_dir, &bytes)?;

        // Record the installed digest (see step 4b) + declared egress.
        self.record_installed_digest(package.id, &chosen.version, digest);
        self.record_installed_egress(package.id, artifact.declared_egress);
        self.completed
            .lock()
            .expect("completed installations lock poisoned")
            .push(installation);

        // 7. Activate on next restart (Jellyfin's model).
        if let Some(lifecycle) = &self.lifecycle {
            lifecycle.mark_restart_required();
        }
        tracing::info!(
            package = name,
            version = chosen.version,
            plugin = %package.id,
            "wasm plugin installed; restart required to activate"
        );

        // After the restart is flagged: stopping the Update Plugins task can
        // drop the install here, with the plugin already staged.
        self.announce_plugin(event, package.id, Some(name), Some(&chosen.version))
            .await;
        self.replace_image(package).await;
        Ok(())
    }

    fn cancel_installation(&self, package_id: Uuid) {
        let mut current = self.current_installations();
        if let Some(index) = current.iter().position(|(id, _)| *id == package_id) {
            // Refused when the install ended just now: nothing is left to cancel.
            let _ = current.remove(index).1.send(());
        }
    }

    fn completed_installations(&self) -> Vec<InstallationInfo> {
        self.completed
            .lock()
            .expect("completed installations lock poisoned")
            .clone()
    }

    fn hold_plugin_files(&self, id: Uuid) -> Option<PluginFilesHold<'_>> {
        let hold = self
            .file_writes
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        (!self.is_removed(id)).then_some(PluginFilesHold(Some(hold)))
    }

    async fn get_plugin_configuration(&self, id: Uuid) -> Result<Vec<u8>, ServiceError> {
        let Some(plugin) = self.find_instance(id) else {
            return Err(ServiceError::not_found(format!("plugin {id}")));
        };
        let config = match tokio::fs::read(self.config_path(id)).await {
            // Overlay the stored values onto the current defaults, so a config
            // saved by an older plugin version (missing newly-added keys) still
            // returns every field at its default — matching how C# deserializes a
            // partial `PluginConfiguration`.
            Ok(bytes) => {
                let (config, rounded) =
                    merge_config(&plugin.default_config, &bytes, plugin.artifact.is_none());
                self.warn_rounded(id, rounded);
                config
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => plugin.default_config.clone(),
            Err(e) => return Err(ServiceError::backend(format!("read plugin config: {e}"))),
        };
        Ok(match plugin.config_view {
            Some(view) => with_hook(config, view),
            None => config,
        })
    }

    async fn set_plugin_configuration(
        &self,
        id: Uuid,
        config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        let Some(plugin) = self.find_instance(id) else {
            return Err(ServiceError::not_found(format!("plugin {id}")));
        };
        let defaults = plugin.default_config.clone();
        // Reject a non-JSON body so a corrupt write can't poison a later read.
        let body = serde_json::from_slice::<serde_json::Value>(&config)
            .map_err(|_| ServiceError::invalid_input("plugin configuration must be valid JSON"))?;
        match body {
            // `if (configuration is not null) { configPlugin.UpdateConfiguration(…); }`
            // (v10.11.8 Jellyfin.Api/Controllers/PluginsController.cs:186-201,
            // unchanged on master): a `null` body is explicitly a NO-OP, and the
            // action still answers 204. Ferrofin stored the literal `null`,
            // after which `merge_config`'s non-object arm made the next GET
            // answer the bare token `null` — an admin-reachable way to destroy a
            // plugin's configuration AND to violate the contract's
            // `BasePluginConfiguration` object shape.
            serde_json::Value::Null => Ok(()),
            serde_json::Value::Object(_) => {
                // Read again keeping each member's raw text, the spelling a
                // number bound into a string field keeps (`bind_json`).
                let members = serde_json::from_slice::<Members>(&config)
                    .map_err(|e| ServiceError::backend(format!("read plugin config: {e}")))?;
                // A compiled-in plugin's default writes a `double` with a
                // fraction; a WASM guest's carries no such rule.
                let integers = plugin.artifact.is_none();
                let projected = project_config(&defaults, &members, integers)?;
                let projected = match plugin.config_save {
                    Some(save) => with_hook(projected, save),
                    None => projected,
                };
                self.write_plugin_file(id, &self.config_path(id), &projected)?;
                // `UpdateConfiguration` raises `ConfigurationChanged` after the
                // save; a consumer's failure is its own.
                if let Some(events) = &self.events {
                    let payload = serde_json::json!({ "Id": id.simple().to_string() }).to_string();
                    if let Err(err) = events.publish(PLUGIN_CONFIGURATION_CHANGED, &payload).await {
                        tracing::debug!(%err, plugin_id = %id, "plugin configuration change not announced");
                    }
                }
                Ok(())
            }
            // The C# deserializes into the plugin's own `ConfigurationType`, so
            // an array or a scalar throws and the request fails. Jellyfin's
            // handler lets that escape as a 500 "Error processing request."; a
            // refused body is a 400 here, which is the accepted divergence
            // already recorded for the malformed-body leg.
            _ => Err(ServiceError::invalid_input(
                "plugin configuration must be a JSON object",
            )),
        }
    }

    async fn get_plugin_private_data(&self, id: Uuid) -> Result<Option<Vec<u8>>, ServiceError> {
        if self.find(id).is_none() {
            return Err(ServiceError::not_found(format!("plugin {id}")));
        }
        match tokio::fs::read(self.private_data_path(id)).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ServiceError::backend(format!(
                "read plugin private data: {e}"
            ))),
        }
    }

    async fn set_plugin_private_data(&self, id: Uuid, data: Vec<u8>) -> Result<(), ServiceError> {
        if self.find(id).is_none() {
            return Err(ServiceError::not_found(format!("plugin {id}")));
        }
        // `atomic_write` writes a private temporary file and renames it over.
        self.write_plugin_file(id, &self.private_data_path(id), &data)
    }

    async fn plugin_image(&self, id: Uuid) -> Result<Option<PluginImage>, ServiceError> {
        Ok(self.find(id).and_then(|p| p.image.clone()))
    }

    async fn get_repositories(&self) -> Result<Vec<RepositoryInfo>, ServiceError> {
        self.configured_repositories().await
    }

    /// Port of `PackageController.SetRepositories`:
    ///
    /// ```text
    /// _serverConfigurationManager.Configuration.PluginRepositories = repositoryInfos;
    /// _serverConfigurationManager.SaveConfiguration();
    /// ```
    ///
    /// The write lands in the SAME document `GET|POST /System/Configuration`
    /// serves, so the two surfaces can no longer disagree.
    async fn set_repositories(
        &self,
        repositories: Vec<RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        let Some(config) = &self.config else {
            let mut state = self.state.lock().expect("plugin state lock poisoned");
            state.repositories = repositories;
            return self.persist(&state);
        };
        self.migrate_legacy_repositories(config.as_ref()).await?;
        config
            .edit_configuration(Box::new(|configuration| {
                configuration.plugin_repositories = repositories;
                true
            }))
            .await
    }

    async fn list_packages(&self) -> Result<Vec<PackageInfo>, ServiceError> {
        // Fetch and aggregate the enabled repositories' plugin manifests (each a
        // JSON `PackageInfo[]`), mirroring `InstallationManager.GetAvailablePackages`.
        // A repository that is unreachable, answers a non-2xx status or serves
        // malformed JSON is skipped with a warning rather than failing the whole
        // catalog. What this lists is installable via `install_package` when the
        // installer is armed.
        let repos: Vec<RepositoryInfo> = self
            .configured_repositories()
            .await?
            .into_iter()
            .filter(|r| r.enabled)
            .collect();
        let mut packages: Vec<PackageInfo> = Vec::new();
        // The runtime-loaded plugins, whose images the catalog populates.
        let installed: Vec<(Uuid, String)> = self
            .live_plugins()
            .filter(|plugin| plugin.artifact.is_some())
            .map(|plugin| (plugin.descriptor.id, plugin.descriptor.version.clone()))
            .collect();
        // Manifests are small JSON documents: a total deadline plus a
        // streamed size cap, so a hostile/hung repository can neither OOM
        // the server nor pin the task (GET /Packages is admin-only, but the
        // repository is remote and untrusted). Otherwise `NamedClient.Default`'s
        // defaults, as `InstallationManager.GetPackages` has.
        let client = ferrofin_util::http_client::builder(ferrofin_health::USER_AGENT)
            .timeout(REPO_FETCH_TIMEOUT)
            .build()
            .map_err(|e| ServiceError::backend(format!("building repository client: {e}")))?;
        for repo in repos {
            let Some(url) = repo.url.as_deref().filter(|u| !u.is_empty()) else {
                continue;
            };
            // `GetAvailablePackages` passes `repository.Name ?? "Unnamed Repo"`.
            let repo_name = repo
                .name
                .clone()
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "Unnamed Repo".to_owned());
            // An operator's URL can carry a token: its scheme and host only.
            let source = ferrofin_util::source_url::redact_url(url);
            let body = match client.get(url).send().await {
                // `GetFromJsonAsync` throws on a non-2xx status, a redirect the
                // client did not follow included, and `GetPackages` lists nothing.
                Ok(resp) if !resp.status().is_success() => {
                    tracing::warn!(
                        repository = %repo_name,
                        url = %source,
                        status = resp.status().as_u16(),
                        "plugin repository manifest request failed"
                    );
                    continue;
                }
                Ok(resp) => match read_capped(resp, MAX_MANIFEST_BYTES, &source).await {
                    Ok(body) => body,
                    Err(e) => {
                        tracing::warn!(repository = %repo_name, url = %source, error = %e, "failed to read plugin repository manifest");
                        continue;
                    }
                },
                Err(e) => {
                    tracing::warn!(repository = %repo_name, url = %source, error = %e.without_url(), "failed to fetch plugin repository manifest");
                    continue;
                }
            };
            let list = match serde_json::from_slice::<Vec<PackageInfo>>(&body) {
                Ok(list) => list,
                Err(e) => {
                    tracing::warn!(repository = %repo_name, url = %source, error = %e, "plugin repository manifest was not valid JSON");
                    continue;
                }
            };
            for mut package in list {
                for v in &mut package.versions {
                    // Stamp provenance from the repository we actually fetched
                    // from — the manifest's own repositoryName/Url claims are
                    // attacker-controlled, and the install path's repositoryUrl
                    // filter + loopback exemption rely on these fields being
                    // true (Jellyfin stamps them the same way in
                    // `InstallationManager.GetPackages`).
                    v.repository_name.clone_from(&repo_name);
                    url.clone_into(&mut v.repository_url);
                    // `VersionNumber` is a computed getter in C#, so it is on the
                    // wire for every entry; a manifest never carries the key.
                    v.fill_version_number();
                }
                self.populate_image(&package, &installed, url).await;
                // "Only show plugins that are greater than or equal to
                // targetAbi" — the compatibility filter Ferrofin was missing,
                // which over-listed versions built for a newer server.
                package.versions.retain(|v| {
                    abi_is_compatible(&self.application_version, v.target_abi.as_deref())
                        && self.runs_plugin_abi(v.target_abi.as_deref())
                });
                // "Don't add a package that doesn't have any compatible versions."
                if package.versions.is_empty() {
                    continue;
                }
                // "Where repositories have the same content, the details from the
                // first is taken": a second repository listing the same plugin
                // merges its versions into the existing entry rather than adding a
                // duplicate package.
                // `FilterPackages(result, package.Name, package.Id)`: the guid
                // wins when it is non-empty, and the name branch is
                // `OrdinalIgnoreCase`, not a `ToLower()` comparison.
                let existing = packages.iter_mut().find(|p| {
                    if package.id.is_nil() {
                        equals_ordinal_ignore_case(&p.name, &package.name)
                    } else {
                        p.id == package.id
                    }
                });
                if let Some(existing) = existing {
                    merge_sorted_versions(&mut existing.versions, package.versions);
                } else {
                    packages.push(package);
                }
            }
        }
        // NOTE: the compiled-in plugins are deliberately NOT appended here.
        // `PackageController.GetPackages` returns `GetAvailablePackages()` and
        // nothing else — the catalogue is what is available to INSTALL from a
        // repository, while installed plugins live at `/Plugins`. Ferrofin used
        // to synthesize an entry per compiled-in extension so the dashboard's
        // plugin-detail page could resolve one, but that advertised a package
        // `install_package` then refuses ("belongs to a compiled-in extension")
        // and was the only remaining body difference against Jellyfin on an
        // identically-configured repository. The detail-page lookup keeps
        // working: the synthesis moved to `find_package`, which is the only
        // caller that needed it.
        Ok(packages)
    }

    /// Port of `PackageController.GetPackageInfo`: `None` for a plugin bundled
    /// with the server before any repository is fetched, else
    /// `InstallationManager.FilterPackages` over the aggregated catalogue, with
    /// a fallback to the compiled-in extensions.
    async fn find_package(
        &self,
        name: Option<&str>,
        assembly_guid: Option<Uuid>,
    ) -> Result<Option<PackageInfo>, ServiceError> {
        if self.is_bundled_plugin(name, assembly_guid) {
            return Ok(None);
        }
        let catalog = self.list_packages().await?;
        if let Some(found) = filter_packages(&catalog, name, assembly_guid) {
            return Ok(Some(found.clone()));
        }
        // A compiled-in extension is a real, installed package that no
        // repository lists. The dashboard's plugin-detail page asks for it by
        // name + assemblyGuid, so resolve it here rather than 404ing — without
        // putting it in the installable catalogue.
        let synthesized: Vec<PackageInfo> = self
            .live_plugins()
            .map(|plugin| PackageInfo {
                name: plugin.descriptor.name.clone(),
                description: plugin.descriptor.description.clone(),
                overview: plugin.descriptor.description.clone(),
                owner: "Ferrofin (compiled-in)".to_owned(),
                category: "General".to_owned(),
                id: plugin.descriptor.id,
                versions: vec![VersionInfo {
                    version: plugin.descriptor.version.clone(),
                    version_number: plugin.descriptor.version.clone(),
                    repository_name: "Ferrofin built-in".to_owned(),
                    ..VersionInfo::default()
                }],
                image_url: None,
            })
            .collect();
        Ok(filter_packages(&synthesized, name, assembly_guid).cloned())
    }

    async fn get_configuration_pages(
        &self,
    ) -> Result<Vec<ferrofin_model::plugins::ConfigurationPageInfo>, ServiceError> {
        // A DISABLED plugin's pages are hidden entirely — matching Jellyfin,
        // where a disabled plugin is never instantiated so `IHasWebPages`
        // yields nothing. This matters beyond fidelity: a settings page is
        // HTML/JS served to the admin's browser (outside the WASM sandbox),
        // and Disable is the kill switch an admin reaches for — it must
        // disarm this surface too.
        let plugins: Vec<&RegisteredPlugin> = self.live_plugins().collect();
        let enabled_flags: Vec<bool> = {
            let state = self.state.lock().expect("plugin state lock poisoned");
            plugins
                .iter()
                .map(|p| Self::effective_enabled(&state, p))
                .collect()
        };
        let mut pages = Vec::new();
        for (plugin, enabled) in plugins.into_iter().zip(enabled_flags) {
            if !enabled {
                continue;
            }
            // A page declared main-menu-enabled can be vetoed by the plugin's
            // own stored configuration (the Intro Skipper convention:
            // `EnableInMainMenu = Configuration.EnableMainMenu ?? true`).
            let menu_allowed = self
                .get_plugin_configuration(plugin.descriptor.id)
                .await
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|v| v.get("EnableMainMenu").and_then(serde_json::Value::as_bool))
                .unwrap_or(true);
            for page in &plugin.config_pages {
                pages.push(ferrofin_model::plugins::ConfigurationPageInfo {
                    name: page.name.clone(),
                    enable_in_main_menu: page.enable_in_main_menu && menu_allowed,
                    menu_section: None,
                    menu_icon: page.menu_icon.clone(),
                    // `ConfigurationPageInfo`'s constructor: the page's own
                    // label, or the plugin's name when it has none.
                    display_name: Some(
                        page.display_name
                            .clone()
                            .filter(|name| !name.trim().is_empty())
                            .unwrap_or_else(|| plugin.descriptor.name.clone()),
                    ),
                    plugin_id: Some(plugin.descriptor.id),
                });
            }
        }
        Ok(pages)
    }

    async fn get_configuration_page(
        &self,
        name: &str,
    ) -> Result<Option<PluginConfigPage>, ServiceError> {
        // Same disabled-plugin gate as `get_configuration_pages`: this
        // endpoint is unauthenticated (matching Jellyfin), so a disabled
        // plugin's page must not remain fetchable by name.
        let state = self.state.lock().expect("plugin state lock poisoned");
        Ok(self
            .live_plugins()
            .filter(|plugin| Self::effective_enabled(&state, plugin))
            .find_map(|plugin| {
                plugin
                    .config_pages
                    .iter()
                    .find(|page| page.name.eq_ignore_ascii_case(name))
                    .cloned()
            }))
    }
}

/// `config` changed by `hook` (a plugin's read view or save hook), when it is
/// an object.
fn with_hook(
    config: Vec<u8>,
    hook: fn(&mut serde_json::Map<String, serde_json::Value>),
) -> Vec<u8> {
    match serde_json::from_slice::<serde_json::Value>(&config) {
        Ok(serde_json::Value::Object(mut members)) => {
            hook(&mut members);
            serde_json::to_vec(&members).unwrap_or(config)
        }
        _ => config,
    }
}

/// Overlays a stored config's top-level keys onto the current defaults, so a
/// config saved by an older plugin version still returns every field (missing
/// keys keep their default).
///
/// Nested objects are overlaid the same way, at every depth outside a list, as
/// [`overlay`] says.
///
/// A stored document that is not an object falls back to the DEFAULTS rather
/// than to the raw bytes: this endpoint's contract is a
/// `BasePluginConfiguration` object, and answering with whatever a corrupted
/// file happens to hold would hand a client a shape its config type cannot
/// bind. [`FerrofinPluginManager::set_plugin_configuration`] no longer writes a
/// non-object, so this arm only covers a file damaged out of band.
///
/// The two sides are tested SEPARATELY, because only the stored side justifies
/// discarding anything. A plugin registered with non-object DEFAULT bytes has
/// no object to overlay onto — but the caller's saved configuration is not
/// damaged and must survive, so it is returned as it is. Collapsing both cases
/// into one `else` arm (which the original `let (Ok(Object), Ok(Object))`
/// pattern did) threw away a perfectly valid stored config in favour of raw
/// default bytes.
///
/// With `integers` (a compiled-in plugin, as [`project_config`]'s), a
/// fraction stored for an `int` setting is read rounded
/// ([`round_stored_fractions`]); the names of the settings rounded come back
/// beside the document.
fn merge_config(defaults: &[u8], stored: &[u8], integers: bool) -> (Vec<u8>, Vec<String>) {
    let parsed_stored = serde_json::from_slice::<serde_json::Value>(stored);
    match (
        serde_json::from_slice::<serde_json::Value>(defaults),
        parsed_stored,
    ) {
        (Ok(serde_json::Value::Object(mut base)), Ok(serde_json::Value::Object(mut over))) => {
            let rounded = if integers {
                round_stored_fractions(&base, &mut over)
            } else {
                Vec::new()
            };
            overlay(&mut base, over);
            let merged = serde_json::to_vec(&serde_json::Value::Object(base))
                .unwrap_or_else(|_| stored.to_vec());
            (merged, rounded)
        }
        // The stored document IS a usable object; there is simply nothing to
        // merge it onto.
        (_, Ok(serde_json::Value::Object(_))) => (stored.to_vec(), Vec::new()),
        // The stored document is missing, unparseable or not an object.
        _ => (defaults.to_vec(), Vec::new()),
    }
}

/// Rounds each fraction `settings` holds for an `int` setting of `defaults`
/// to the nearest whole number, halves away from zero (`1.5` reads as `2`,
/// `0.5` as `1`), at every depth a save binds ([`bind_json`]); returns the
/// names of the settings rounded, sorted and once each. A whole number stored
/// as a `double` (`15.0`) is read as the integer, as a save stores it
/// ([`integral`]), and is not counted. `defaults` and `settings` are a compiled-in
/// plugin's default and stored configuration, whose integer default marks an
/// `int` ([`bind_number`]).
///
/// v1.6.0 and v1.6.1 saved a fraction there (the Intro Skipper page steps its
/// offsets by 0.5), which a save refuses since (gl-2159) and an `i32` field
/// cannot read. Upstream never stores one, so there is no reading to port:
/// rounding is the owner's choice (gl-2163). The plugin manager's read, the
/// export to Jellyfin and the adoption of an exported document apply it; no
/// file is rewritten, and the next save stores the whole number.
pub fn round_stored_fractions(
    defaults: &serde_json::Map<String, serde_json::Value>,
    settings: &mut serde_json::Map<String, serde_json::Value>,
) -> Vec<String> {
    let mut rounded = Vec::new();
    round_members(defaults, settings, &mut rounded);
    rounded.sort_unstable();
    rounded.dedup();
    rounded
}

/// [`round_stored_fractions`] over the `members` of an object `schema` types.
fn round_members(
    schema: &serde_json::Map<String, serde_json::Value>,
    members: &mut serde_json::Map<String, serde_json::Value>,
    rounded: &mut Vec<String>,
) {
    for (key, value) in members.iter_mut() {
        if let Some(slot) = schema.get(key) {
            round_value(slot, value, key, rounded);
        }
    }
}

/// [`round_stored_fractions`] over the `value` of the setting `key`, whose
/// type `slot` gives: a list's elements by its first, as [`bind_json`] binds
/// them.
fn round_value(
    slot: &serde_json::Value,
    value: &mut serde_json::Value,
    key: &str,
    rounded: &mut Vec<String>,
) {
    use serde_json::Value;
    match (slot, value) {
        (Value::Object(schema), Value::Object(members)) => round_members(schema, members, rounded),
        (Value::Array(example), Value::Array(elements)) => {
            if let Some(slot) = example.first() {
                for element in elements {
                    round_value(slot, element, key, rounded);
                }
            }
        }
        (Value::Number(slot), Value::Number(number)) if !slot.is_f64() && number.is_f64() => {
            let Some(stored) = number.as_f64() else {
                return;
            };
            if let Some(whole) = serde_json::Number::from_f64(stored.round()) {
                *number = integral(whole);
            }
            if stored.fract() != 0.0 {
                rounded.push(key.to_owned());
            }
        }
        _ => {}
    }
}

/// Puts each of `over`'s members into `base`, the way `LoadConfiguration`'s
/// typed read fills the configuration class: a nested object `over` holds is
/// overlaid onto `base`'s in turn, so a member it lacks keeps its default.
/// A nested default of `{}` (a map, `docs/EXTENSIONS.md`) has nothing to fill
/// from, so it ends up as stored, and a list is never filled, as a save binds
/// them ([`bind_json`]).
fn overlay(
    base: &mut serde_json::Map<String, serde_json::Value>,
    over: serde_json::Map<String, serde_json::Value>,
) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(serde_json::Value::Object(slot)), serde_json::Value::Object(nested)) => {
                overlay(slot, nested);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Projects a posted configuration object onto the plugin's own schema, the way
/// `JsonSerializer.DeserializeAsync(Request.Body, configPlugin.ConfigurationType)`
/// does (v12.4 Jellyfin.Api/Controllers/PluginsController.cs:199).
///
/// A typed deserialize has three consequences a raw byte-store does not, all
/// three observable on the wire, and all but the first at every depth
/// ([`bind_object`]):
///   * a key the configuration type does not declare is DROPPED — Ferrofin
///     round-tripped `{"Bogus":"zzz"}` for ever. Below the top level a key the
///     default lacks is kept instead, since the object may be a dictionary
///     ([`bind_json`]);
///   * a value of the wrong JSON kind THROWS — an array where a number belongs,
///     say. A number or a bool posted for a string field is the exception:
///     `JsonStringConverter` reads it as its text ([`bind_json`]);
///   * a key the body omits falls back to the C# property default rather than to
///     whatever was stored, which is what the merge onto `defaults` gives.
///
/// A number field also reads a string holding a number, as `JsonDefaults`'
/// `AllowReadingFromString` does, and stores the number ([`bind_json`]).
/// With `integers`, a number field whose default is an integer is an `int`,
/// which refuses a fraction ([`bind_number`]).
///
/// The schema is the plugin's `default_config`. When a plugin declares none
/// (`RegisteredPlugin::new`'s `{}`, and any WASM guest that ships no default
/// document) there is no type to project onto, so the object is stored as it
/// arrives — the pre-existing behaviour, kept deliberately rather than silently
/// emptying a schemaless plugin's configuration.
fn project_config(
    defaults: &[u8],
    body: &Members,
    integers: bool,
) -> Result<Vec<u8>, ServiceError> {
    let Ok(serde_json::Value::Object(schema)) =
        serde_json::from_slice::<serde_json::Value>(defaults)
    else {
        return serde_json::to_vec(body)
            .map_err(|e| ServiceError::backend(format!("serialize plugin config: {e}")));
    };
    if schema.is_empty() {
        return serde_json::to_vec(body)
            .map_err(|e| ServiceError::backend(format!("serialize plugin config: {e}")));
    }
    let out = bind_object(&schema, body, true, integers).map_err(|key| {
        ServiceError::invalid_input(format!(
            "plugin configuration field {key} has the wrong type"
        ))
    })?;
    serde_json::to_vec(&serde_json::Value::Object(out))
        .map_err(|e| ServiceError::backend(format!("serialize plugin config: {e}")))
}

/// A posted configuration object's members, each kept as its raw JSON text.
type Members<'a> = BTreeMap<String, &'a RawValue>;

/// Binds each of a posted object's `members` that `schema` declares as
/// [`bind_json`] does, and drops the others, as the deserializer does
/// ([`bind_json`] keeps them below the top level). `Err` names the first member
/// that does not bind.
///
/// With `defaults`, `schema`'s values are the type's defaults and fill the
/// members the object omits. Without, they are an example (a list's first
/// element, which is data), so an omitted member stays out. `integers` is
/// [`project_config`]'s.
fn bind_object(
    schema: &serde_json::Map<String, serde_json::Value>,
    members: &Members,
    defaults: bool,
    integers: bool,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let mut out = if defaults {
        schema.clone()
    } else {
        serde_json::Map::new()
    };
    for (key, raw) in members {
        let Some(slot) = schema.get(key) else {
            continue; // unknown key: the deserializer drops it
        };
        let bound = bind_json(slot, raw, defaults, integers).ok_or_else(|| key.clone())?;
        out.insert(key.clone(), bound);
    }
    Ok(out)
}

/// What the posted JSON `raw` binds to in the field `slot` types, or `None`
/// where the C# deserializer throws.
///
/// A string field also takes a number or a bool, as the token's raw text:
/// `JsonDefaults` registers `JsonStringConverter` (`JsonDefaults.cs:45`), whose
/// `Read` returns any token that is not a string as its UTF-8 text, so `1e3`
/// stays `"1e3"`. An object or an array there throws.
///
/// `JsonDefaults` reads numbers with `NumberHandling = AllowReadingFromString`
/// (`src/Jellyfin.Extensions/Json/JsonDefaults.cs:34`), so a number field also
/// takes a string holding a JSON number, and stores the number. That is what
/// every settings page sends: an `<input type="number">`'s `.value` is a
/// string (TMDb's `MaxCastMembers`, MusicBrainz's `RateLimit`). The string is
/// read with JSON's number grammar, which is stricter than .NET's (`"+1"` and
/// `".5"` are refused). Anything else binds as [`same_json_kind`] says.
///
/// A number field stores a whole number as an integer ([`integral`]), so a
/// `"15.0"` posted for an `int` field is read back by the provider's integer
/// field rather than failing its whole configuration. With `integers`, a
/// fraction posted for an `int` field is refused ([`bind_number`]).
///
/// The C# binds the whole body into the configuration type, so a nested object
/// field binds the members its default names as the configuration does
/// ([`bind_object`]), and a list binds each element as its default's first
/// element does; both take `null`, as a reference-type property does. A nested
/// object keeps the members its default lacks as posted: it may be a
/// `Dictionary<string, T>`, which keeps every key (gl-1872).
///
/// A nested object field also refills the members the post omits from its
/// default, as a C# class's omitted properties keep their defaults. The C#
/// replaces a dictionary instead, but the default document cannot tell a map
/// from a class, so the rule is documented for plugin authors (gl-1878;
/// `docs/EXTENSIONS.md`, the WIT `default-config`): a map whose entries a user
/// may remove defaults to `{}`, which has no schema and is stored as posted.
///
/// shortcut: the default document is the only schema, so a list whose default is
/// empty keeps its elements as posted, and a nested object keeps the keys its
/// default lacks unbound (a class drops them in the C#); give plugins a declared
/// schema if one needs either.
fn bind_json(
    slot: &serde_json::Value,
    raw: &RawValue,
    defaults: bool,
    integers: bool,
) -> Option<serde_json::Value> {
    match slot {
        serde_json::Value::Object(schema) if !schema.is_empty() => {
            let Some(members) = serde_json::from_str::<Option<Members>>(raw.get()).ok()? else {
                return Some(serde_json::Value::Null);
            };
            let mut out = bind_object(schema, &members, defaults, integers).ok()?;
            for (key, raw) in members.iter().filter(|(key, _)| !schema.contains_key(*key)) {
                out.insert(key.clone(), serde_json::from_str(raw.get()).ok()?);
            }
            return Some(serde_json::Value::Object(out));
        }
        serde_json::Value::Array(example) if !example.is_empty() => {
            return match serde_json::from_str::<Option<Vec<&RawValue>>>(raw.get()).ok()? {
                Some(elements) => elements
                    .into_iter()
                    .map(|raw| bind_json(&example[0], raw, false, integers))
                    .collect::<Option<Vec<_>>>()
                    .map(serde_json::Value::Array),
                None => Some(serde_json::Value::Null),
            };
        }
        _ => {}
    }
    let value = serde_json::from_str::<serde_json::Value>(raw.get()).ok()?;
    match (slot, value) {
        (
            serde_json::Value::String(_),
            serde_json::Value::Number(_) | serde_json::Value::Bool(_),
        ) => Some(serde_json::Value::String(raw.get().to_owned())),
        (serde_json::Value::Number(slot), serde_json::Value::String(text)) => {
            // No surrounding whitespace, which .NET's number reader rejects too.
            (text.trim() == text)
                .then(|| serde_json::from_str::<serde_json::Number>(&text).ok())
                .flatten()
                .and_then(|number| bind_number(slot, number, integers))
        }
        (serde_json::Value::Number(slot), serde_json::Value::Number(number)) => {
            bind_number(slot, number, integers)
        }
        (slot, value) => same_json_kind(slot, &value).then_some(value),
    }
}

/// `number` bound into the number field `slot` types, as an integer when it
/// is whole ([`integral`]). With `integers`, an integer `slot` is a C# `int`,
/// since a compiled-in plugin's default writes a `double` with a fraction
/// (`1.0`), so a fraction there is `None`, as the deserializer refuses it.
fn bind_number(
    slot: &serde_json::Number,
    number: serde_json::Number,
    integers: bool,
) -> Option<serde_json::Value> {
    let number = integral(number);
    let refused = integers && !slot.is_f64() && number.is_f64();
    (!refused).then_some(serde_json::Value::Number(number))
}

/// `number` as an integer when it is a whole number a `double` holds exactly
/// (`15.0`, `1e1`, `-0`), and unchanged otherwise (`1.5`, or an integer already).
fn integral(number: serde_json::Number) -> serde_json::Number {
    // 2^53: every integer up to it has an exact `double`.
    const EXACT: f64 = 9_007_199_254_740_992.0;
    match number.as_f64() {
        Some(value) if number.is_f64() && value.fract() == 0.0 && value.abs() <= EXACT => {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "a whole number within 2^53 converts to i64 exactly"
            )]
            let whole = value as i64;
            serde_json::Number::from(whole)
        }
        _ => number,
    }
}

/// Whether `value` can bind to the field `slot` types.
///
/// One `Number` class, as .NET has: a `double RateLimit` accepts the integer
/// `1` and an `int MaxCastMembers` accepts `15`; only a fraction for an `int`
/// is refused, which is [`bind_number`]'s to say. A `null` is accepted
/// for any field, as a C# reference-type or nullable property takes it; the
/// deserializer refuses it for a non-nullable value type (an `int`, a `bool`, an
/// enum), which the default document cannot tell apart (gl-1735).
fn same_json_kind(slot: &serde_json::Value, value: &serde_json::Value) -> bool {
    use serde_json::Value::{Array, Bool, Null, Number, Object, String as Str};
    matches!(
        (slot, value),
        (_, Null)
            | (Null, _)
            | (Bool(_), Bool(_))
            | (Number(_), Number(_))
            | (Str(_), Str(_))
            | (Array(_), Array(_))
            | (Object(_), Object(_))
    )
}

#[cfg(test)]
mod tests {
    mod cancel_installation;
    mod contract_versions;
    mod delete_on_startup;
    mod plugin_id_move;
    mod repository_images;

    use super::{
        FerrofinPluginManager, RegisteredPlugin, abi_is_compatible, merge_config,
        parse_dotnet_version, project_config,
    };
    use ferrofin_model::updates::RepositoryInfo;
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::events::{PLUGIN_INSTALLED, PLUGIN_UNINSTALLED, PLUGIN_UPDATED};
    use ferrofin_traits::plugins::{
        PluginDescriptor, PluginImage, PluginImageSource, PluginManager,
    };
    use uuid::Uuid;

    #[test]
    fn merge_config_fills_missing_keys_and_keeps_stored() {
        let defaults = br#"{"A":1,"B":true,"C":"x"}"#;
        let stored = br#"{"A":9,"D":"extra"}"#;
        let merged: serde_json::Value =
            serde_json::from_slice(&merge_config(defaults, stored, true).0).unwrap();
        assert_eq!(merged["A"], 9); // stored overrides default
        assert_eq!(merged["B"], true); // missing key filled from default
        assert_eq!(merged["C"], "x");
        // A key outside the schema can only be in the file if it was written
        // before `project_config` existed, or by hand; the merge still surfaces
        // it rather than silently dropping a value the admin can see on disk.
        assert_eq!(merged["D"], "extra");
        // A file damaged out of band answers with the schema, not with the
        // damage: the route's contract is a `BasePluginConfiguration` object.
        assert_eq!(merge_config(defaults, b"not json", true).0, defaults);
        assert_eq!(merge_config(defaults, b"[1,2]", true).0, defaults);
        // But a plugin whose DEFAULTS are not an object has nothing to overlay
        // onto — and that is no reason to discard a perfectly good stored
        // configuration. (It used to: one `let (Ok(Object), Ok(Object))` pattern
        // covered both sides, so a plugin registered with non-object default
        // bytes served those raw bytes and silently lost the admin's saved
        // values.)
        assert_eq!(merge_config(b"[]", stored, true).0, stored);
        assert_eq!(merge_config(b"not json either", stored, true).0, stored);
    }

    /// `GetPluginConfiguration` answers the configuration `LoadConfiguration`
    /// read into the plugin's type, so a nested member a file saved by an older
    /// plugin version lacks has its default, as the top-level ones do, at every
    /// depth. A nested default of `{}` is a map (`docs/EXTENSIONS.md`) and is
    /// answered as stored, a stored `null` stays `null`, and a list is never
    /// filled, as a save binds them.
    #[test]
    fn a_stored_nested_object_is_filled_from_its_default() {
        let defaults = br#"{"Inner":{"A":1,"B":2},"Outer":{"Inner":{"A":1,"B":2}},"Map":{},
            "Null":{"A":1},"List":[{"A":1,"B":2}]}"#;
        let stored = br#"{"Inner":{"A":9},"Outer":{"Inner":{"A":9}},"Map":{"k":1},
            "Null":null,"List":[{"A":5}]}"#;
        let merged: serde_json::Value =
            serde_json::from_slice(&merge_config(defaults, stored, true).0).unwrap();
        assert_eq!(
            merged,
            serde_json::json!({
                "Inner": {"A": 9, "B": 2},
                "Outer": {"Inner": {"A": 9, "B": 2}},
                "Map": {"k": 1},
                "Null": null,
                "List": [{"A": 5}],
            })
        );
    }

    /// `POST /Plugins/{id}/Configuration` deserializes into the plugin's own
    /// configuration TYPE (PluginsController.cs:194), which drops keys the type
    /// does not declare and throws on a value of the wrong kind. Measured
    /// against a live 10.11.8: posting `{"RateLimit":3,"Bogus":"zzz"}` to
    /// MusicBrainz reads back without `Bogus`.
    #[test]
    fn a_config_write_is_projected_onto_the_plugin_schema() {
        fn body(json: &str) -> super::Members<'_> {
            serde_json::from_str(json).unwrap()
        }
        let defaults =
            br#"{"Server":"https://musicbrainz.org","RateLimit":1.0,"ReplaceArtistName":false}"#;

        let full = project_config(defaults, &body(r#"{"RateLimit":9}"#), true).unwrap();
        let full: serde_json::Value = serde_json::from_slice(&full).unwrap();
        assert_eq!(full["RateLimit"], 9);
        // An absent key falls back to the C# property default, not to whatever
        // a previous write stored — the C# does a full replace.
        assert_eq!(full["Server"], "https://musicbrainz.org");
        assert_eq!(full["ReplaceArtistName"], false);

        let dropped =
            project_config(defaults, &body(r#"{"RateLimit":3,"Bogus":"zzz"}"#), true).unwrap();
        let dropped: serde_json::Value = serde_json::from_slice(&dropped).unwrap();
        assert!(dropped.get("Bogus").is_none());

        // A `double` field takes an integer literal, as .NET does.
        assert!(project_config(defaults, &body(r#"{"RateLimit":2.5}"#), true).is_ok());
        // `AllowReadingFromString`: a number field reads a string holding a
        // number, what the settings page's `<input type="number">` posts, and
        // stores the number.
        for (posted, stored) in [("2", serde_json::json!(2)), ("1.5", serde_json::json!(1.5))] {
            let read = project_config(
                defaults,
                &body(&format!(r#"{{"RateLimit":"{posted}"}}"#)),
                true,
            )
            .unwrap();
            let read: serde_json::Value = serde_json::from_slice(&read).unwrap();
            assert_eq!(read["RateLimit"], stored, "{posted:?}");
        }
        // A whole number is stored as an integer, so an `int` field reads it:
        // the page's `<input type="number">` accepts `15.0` and `1e1` too.
        for (posted, stored) in [("15.0", 15), ("1e1", 10), ("-0", 0)] {
            for value in [format!(r#""{posted}""#), posted.to_owned()] {
                let read = project_config(
                    defaults,
                    &body(&format!(r#"{{"RateLimit":{value}}}"#)),
                    true,
                )
                .unwrap();
                let read: serde_json::Value = serde_json::from_slice(&read).unwrap();
                assert_eq!(read["RateLimit"], serde_json::json!(stored), "{value}");
                assert!(
                    read["RateLimit"].is_i64(),
                    "{value} is stored as an integer"
                );
            }
        }
        // …but a string that is not a number is refused, as is a padded one.
        for posted in ["abc", "", " 2"] {
            let err = project_config(
                defaults,
                &body(&format!(r#"{{"RateLimit":"{posted}"}}"#)),
                true,
            )
            .unwrap_err();
            assert!(
                matches!(err, ServiceError::InvalidInput(_)),
                "{posted:?}: {err:?}"
            );
        }

        // A schemaless plugin has no type to project onto, so its object is
        // stored as it arrives.
        let raw = project_config(b"{}", &body(r#"{"Anything":[1,2]}"#), true).unwrap();
        let raw: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(raw["Anything"], serde_json::json!([1, 2]));
    }

    /// The deserializer binds the whole body into the configuration type, so
    /// every depth binds as the top level does (gl-777): a nested object keeps
    /// its defaults for the members the post omits, a list's elements bind as
    /// its default's first element, and a wrong kind anywhere refuses the save.
    /// Unlike the top level, a nested object keeps the members it does not
    /// declare, as posted (gl-1872).
    #[test]
    fn a_nested_config_write_is_projected_at_every_depth() {
        fn project(json: &str) -> Result<serde_json::Value, ServiceError> {
            let defaults = br#"{"Limits":{"Max":1,"Label":"a"},"Ports":[0],"Tags":["t"],"Rules":[{"Match":"m","Weight":1}],"Free":[]}"#;
            let body: super::Members<'_> = serde_json::from_str(json).unwrap();
            project_config(defaults, &body, true).map(|out| serde_json::from_slice(&out).unwrap())
        }

        let out =
            project(r#"{"Limits":{"Max":"5","Bogus":1},"Ports":["1",2],"Tags":[3,true,"x"]}"#)
                .unwrap();
        assert_eq!(
            out["Limits"],
            serde_json::json!({"Max":5,"Label":"a","Bogus":1})
        );
        assert_eq!(out["Ports"], serde_json::json!([1, 2]));
        assert_eq!(out["Tags"], serde_json::json!(["3", "true", "x"]));
        // The first default element is an example, not the element type's
        // defaults: an element's omitted members are not filled from it.
        let out = project(r#"{"Rules":[{"Match":7,"Extra":1},{"Weight":"2"}]}"#).unwrap();
        assert_eq!(
            out["Rules"],
            serde_json::json!([{"Match":"7","Extra":1},{"Weight":2}])
        );
        // An empty default list has no element type: kept as posted.
        let out = project(r#"{"Free":[1,"x",{"a":[]}]}"#).unwrap();
        assert_eq!(out["Free"], serde_json::json!([1, "x", {"a": []}]));
        // A null class or list is taken, as a C# reference property takes it.
        let out = project(r#"{"Limits":null,"Ports":null}"#).unwrap();
        assert!(out["Limits"].is_null() && out["Ports"].is_null(), "{out}");

        for posted in [
            r#"{"Limits":{"Max":[1]}}"#,
            r#"{"Limits":{"Label":{}}}"#,
            r#"{"Limits":[1]}"#,
            r#"{"Ports":["x"]}"#,
            r#"{"Ports":{}}"#,
            r#"{"Tags":[{}]}"#,
            r#"{"Rules":[1]}"#,
            r#"{"Rules":[{"Weight":"heavy"}]}"#,
        ] {
            let err = project(posted).unwrap_err();
            assert!(
                matches!(err, ServiceError::InvalidInput(_)),
                "{posted}: {err:?}"
            );
        }
    }

    /// A nested object may be a `Dictionary<string, T>`, whose every posted key
    /// the C# keeps, so a key its default lacks is kept as posted (gl-1872); the
    /// keys the default names still bind by the default's types. The top level
    /// is the configuration class itself and still drops an undeclared key.
    #[test]
    fn a_nested_config_write_keeps_keys_the_default_lacks() {
        fn project(json: &str) -> Result<serde_json::Value, ServiceError> {
            let defaults =
                br#"{"Map":{"a":1},"Rows":[{"Id":"x","Weight":1}],"Deep":{"In":{"n":1}}}"#;
            let body: super::Members<'_> = serde_json::from_str(json).unwrap();
            project_config(defaults, &body, true).map(|out| serde_json::from_slice(&out).unwrap())
        }

        let out = project(r#"{"Map":{"a":"2","b":"3"}}"#).unwrap();
        assert_eq!(out["Map"], serde_json::json!({"a":2,"b":"3"}));
        let out = project(r#"{"Deep":{"In":{"n":"2","m":"x"},"Out":[1]}}"#).unwrap();
        assert_eq!(
            out["Deep"],
            serde_json::json!({"In":{"n":2,"m":"x"},"Out":[1]})
        );
        let out = project(r#"{"Rows":[{"Id":"y","Weight":"2","Note":"n"}]}"#).unwrap();
        assert_eq!(
            out["Rows"],
            serde_json::json!([{"Id":"y","Weight":2,"Note":"n"}])
        );
        let out = project(r#"{"Map":{"a":1},"Bogus":1}"#).unwrap();
        assert!(out.get("Bogus").is_none(), "{out}");
        let err = project(r#"{"Map":{"a":[1],"b":3}}"#).unwrap_err();
        assert!(matches!(err, ServiceError::InvalidInput(_)), "{err:?}");
    }

    /// A nested object refills the entries a post omits from its default, so a
    /// map whose entries a user may remove ships `{}`, which is stored exactly
    /// as posted (gl-1878, the rule in `docs/EXTENSIONS.md` and the WIT
    /// `default-config`).
    #[test]
    fn a_nested_map_default_refills_unless_it_is_empty() {
        fn project(defaults: &str, json: &str) -> serde_json::Value {
            let body: super::Members<'_> = serde_json::from_str(json).unwrap();
            let out = project_config(defaults.as_bytes(), &body, true).unwrap();
            serde_json::from_slice(&out).unwrap()
        }

        let out = project(r#"{"Map":{"a":1}}"#, r#"{"Map":{"b":3}}"#);
        assert_eq!(out["Map"], serde_json::json!({"a":1,"b":3}));
        let out = project(r#"{"Map":{}}"#, r#"{"Map":{"b":3}}"#);
        assert_eq!(out["Map"], serde_json::json!({"b":3}));
        // A save that removed every entry: the default's come back.
        let out = project(r#"{"Map":{"a":1}}"#, r#"{"Map":{}}"#);
        assert_eq!(out["Map"], serde_json::json!({"a":1}));
    }

    fn descriptor(id: Uuid, name: &str, enabled: bool) -> PluginDescriptor {
        PluginDescriptor {
            id,
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
            description: "test plugin".to_owned(),
            enabled,
            has_image: false,
            can_uninstall: false,
            configuration_file_name: None,
            not_supported: false,
        }
    }

    fn manager(plugins: Vec<RegisteredPlugin>) -> (FerrofinPluginManager, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = FerrofinPluginManager::new(plugins, dir.path().to_path_buf());
        (mgr, dir)
    }

    /// Records every published event.
    #[derive(Default)]
    struct Published(std::sync::Mutex<Vec<(String, String)>>);

    #[async_trait::async_trait]
    impl ferrofin_traits::events::EventManager for Published {
        async fn publish(&self, event_type: &str, payload: &str) -> Result<(), ServiceError> {
            self.0
                .lock()
                .expect("lock")
                .push((event_type.to_owned(), payload.to_owned()));
            Ok(())
        }
    }

    /// A saved configuration is announced (`ConfigurationChanged`); a `null`
    /// body changes nothing and announces nothing, a refused one neither.
    #[tokio::test]
    async fn a_configuration_save_is_announced() {
        let id = Uuid::from_u128(0x77);
        let events = Arc::new(Published::default());
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = FerrofinPluginManager::new(
            vec![
                RegisteredPlugin::new(descriptor(id, "Demo", true), None)
                    .with_default_config(br#"{"k":1}"#.to_vec()),
            ],
            dir.path().to_path_buf(),
        )
        .with_events(Arc::clone(&events) as Arc<dyn ferrofin_traits::events::EventManager>);
        mgr.set_plugin_configuration(id, b"null".to_vec())
            .await
            .expect("null");
        assert!(
            mgr.set_plugin_configuration(id, b"[1]".to_vec())
                .await
                .is_err()
        );
        assert!(events.0.lock().expect("lock").is_empty());
        mgr.set_plugin_configuration(id, br#"{"k":2}"#.to_vec())
            .await
            .expect("save");
        assert_eq!(
            *events.0.lock().expect("lock"),
            [(
                super::PLUGIN_CONFIGURATION_CHANGED.to_owned(),
                format!(r#"{{"Id":"{}"}}"#, id.simple())
            )]
        );
    }

    #[tokio::test]
    async fn empty_manager_lists_nothing() {
        let (mgr, _dir) = manager(Vec::new());
        let plugins = mgr.list_plugins().await.expect("list");
        assert!(plugins.is_empty(), "{plugins:?}");
        assert!(mgr.get_plugin(Uuid::new_v4()).await.expect("get").is_none());
    }

    #[tokio::test]
    async fn lists_and_gets_registered_plugin() {
        let id = Uuid::from_u128(1);
        let (mgr, _dir) = manager(vec![RegisteredPlugin::new(
            descriptor(id, "Demo", true),
            None,
        )]);
        let all = mgr.list_plugins().await.expect("list");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "Demo");
        assert!(all[0].enabled);
        assert!(mgr.get_plugin(id).await.expect("get").is_some());
    }

    #[tokio::test]
    async fn disable_persists_across_reload() {
        let id = Uuid::from_u128(2);
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let mgr = FerrofinPluginManager::new(
                vec![RegisteredPlugin::new(descriptor(id, "Demo", true), None)],
                dir.path().to_path_buf(),
            );
            mgr.disable_plugin(id).await.expect("disable");
        }
        // A fresh manager over the same dir sees the persisted disabled flag.
        let mgr = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(descriptor(id, "Demo", true), None)],
            dir.path().to_path_buf(),
        );
        assert!(
            !mgr.get_plugin(id)
                .await
                .expect("get")
                .expect("some")
                .enabled
        );
    }

    /// gl-2069: an enable that turns a plugin on is reported as needing a
    /// restart until the next start, which jellyfin-web's plugin page needs to
    /// show its switch on; a disable clears it, and an enable that changes nothing leaves it.
    #[tokio::test]
    async fn an_enable_that_turns_a_plugin_on_needs_a_restart_until_the_next_start() {
        let id = Uuid::from_u128(2);
        let dir = tempfile::tempdir().expect("tempdir");
        let plugins = || vec![RegisteredPlugin::new(descriptor(id, "Demo", false), None)];
        {
            let mgr = FerrofinPluginManager::new(plugins(), dir.path().to_path_buf());
            assert!(!mgr.restart_required(id));
            mgr.enable_plugin(id).await.expect("enable");
            assert!(mgr.restart_required(id));
            assert!(
                mgr.get_plugin(id)
                    .await
                    .expect("get")
                    .expect("some")
                    .enabled
            );
            mgr.disable_plugin(id).await.expect("disable");
            assert!(!mgr.restart_required(id));
            mgr.enable_plugin(id).await.expect("enable again");
            assert!(mgr.restart_required(id));
        }
        // Memory only: the next start reports the plugin as it is.
        let mgr = FerrofinPluginManager::new(plugins(), dir.path().to_path_buf());
        assert!(!mgr.restart_required(id));
        mgr.enable_plugin(id)
            .await
            .expect("enable an enabled plugin");
        assert!(!mgr.restart_required(id));
    }

    /// A failed save keeps the enable in memory, and its `Restart` with it, so
    /// a retry does not lose the status.
    #[tokio::test]
    async fn an_enable_whose_save_fails_still_needs_a_restart() {
        let id = Uuid::from_u128(2);
        let dir = tempfile::tempdir().expect("tempdir");
        // A file where the plugins directory should be fails every write.
        let not_a_dir = dir.path().join("plugins");
        std::fs::write(&not_a_dir, b"").expect("write");
        let mgr = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(descriptor(id, "Demo", false), None)],
            not_a_dir,
        );
        assert!(mgr.enable_plugin(id).await.is_err());
        assert!(mgr.restart_required(id));
        assert!(mgr.enable_plugin(id).await.is_err());
        assert!(mgr.restart_required(id));
    }

    #[tokio::test]
    async fn enable_unknown_plugin_is_not_found() {
        let (mgr, _dir) = manager(Vec::new());
        assert!(matches!(
            mgr.enable_plugin(Uuid::new_v4()).await,
            Err(ServiceError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn remove_registered_plugin_is_rejected() {
        let id = Uuid::from_u128(3);
        let (mgr, _dir) = manager(vec![RegisteredPlugin::new(
            descriptor(id, "Demo", true),
            None,
        )]);
        assert!(matches!(
            mgr.remove_plugin(id).await,
            Err(ServiceError::InvalidInput(_))
        ));
    }

    /// A plugin reporting `CanUninstall: false` is ignored, not refused —
    /// upstream's `InstallationManager.UninstallPlugin` logs
    /// "Attempt to delete non removable plugin … ignoring request" and returns,
    /// while `PluginsController` still answers `204`. That is the path all six
    /// of Jellyfin's in-tree provider plugins take, so `DELETE /Plugins/{id}`
    /// on a shared id must be `204` here too (it was `400`).
    #[tokio::test]
    async fn remove_non_removable_plugin_is_a_silent_no_op() {
        let id = Uuid::from_u128(31);
        let (mgr, _dir) = manager(vec![
            RegisteredPlugin::new(descriptor(id, "TMDb", true), None).non_removable(),
        ]);
        mgr.remove_plugin(id).await.expect("204, not a rejection");
        // "Ignored" means IGNORED: the plugin is still installed afterwards.
        assert!(mgr.get_plugin(id).await.expect("get").is_some());
    }

    #[tokio::test]
    async fn config_round_trips_with_default() {
        let id = Uuid::from_u128(4);
        let (mgr, _dir) = manager(vec![
            RegisteredPlugin::new(descriptor(id, "Demo", true), None)
                .with_default_config(br#"{"k":1}"#.to_vec()),
        ]);
        // Default until written.
        assert_eq!(
            mgr.get_plugin_configuration(id).await.expect("cfg"),
            br#"{"k":1}"#.to_vec()
        );
        mgr.set_plugin_configuration(id, br#"{"k":2}"#.to_vec())
            .await
            .expect("set");
        assert_eq!(
            mgr.get_plugin_configuration(id).await.expect("cfg"),
            br#"{"k":2}"#.to_vec()
        );
        // Invalid JSON rejected.
        assert!(
            mgr.set_plugin_configuration(id, b"not json".to_vec())
                .await
                .is_err()
        );
    }

    /// A compiled-in plugin's default writes a C# `double` with a fraction, so
    /// an integer default is an `int`: a fraction posted there is refused at
    /// every depth, as the C# deserializer refuses it (gl-2159), and nothing
    /// is saved. A WASM plugin's default carries no such rule, so it takes any
    /// number, as before.
    #[tokio::test]
    async fn a_fraction_is_refused_where_a_compiled_in_default_is_an_integer() {
        let defaults = br#"{"IntroStartOffset":0,"CreditsStartOffset":0.0,"Name":"a","Nested":{"Delay":8},"Rules":[{"Weight":1}]}"#;
        let (compiled, wasm) = (Uuid::from_u128(0x2159), Uuid::from_u128(0x2160));
        let (mgr, _dir) = manager(vec![
            RegisteredPlugin::new(descriptor(compiled, "Compiled", true), None)
                .with_default_config(defaults.to_vec()),
            RegisteredPlugin::new(descriptor(wasm, "Wasm", true), None)
                .with_default_config(defaults.to_vec())
                .with_artifact(std::path::PathBuf::from("demo.wasm")),
        ]);
        let read = |id| {
            let mgr = &mgr;
            async move {
                serde_json::from_slice::<serde_json::Value>(
                    &mgr.get_plugin_configuration(id).await.expect("read"),
                )
                .expect("json")
            }
        };
        for posted in [
            r#"{"IntroStartOffset":1.5,"Name":"b"}"#,
            r#"{"IntroStartOffset":"1.5","Name":"b"}"#,
            r#"{"IntroStartOffset":1e300,"Name":"b"}"#,
            r#"{"Nested":{"Delay":0.5},"Name":"b"}"#,
            r#"{"Rules":[{"Weight":2.5}],"Name":"b"}"#,
        ] {
            let err = mgr
                .set_plugin_configuration(compiled, posted.as_bytes().to_vec())
                .await
                .unwrap_err();
            assert!(
                matches!(err, ServiceError::InvalidInput(_)),
                "{posted}: {err:?}"
            );
            assert_eq!(read(compiled).await["Name"], "a", "{posted} saved nothing");
        }
        // A `double` takes a fraction, and a whole number stays an `int`'s.
        mgr.set_plugin_configuration(
            compiled,
            br#"{"CreditsStartOffset":1.5,"IntroStartOffset":"2.0","Nested":{"Delay":1e1}}"#
                .to_vec(),
        )
        .await
        .expect("save");
        let saved = read(compiled).await;
        assert_eq!(saved["CreditsStartOffset"], 1.5);
        assert!(saved["IntroStartOffset"].is_i64(), "{saved}");
        assert_eq!(saved["IntroStartOffset"], 2);
        assert_eq!(saved["Nested"]["Delay"], 10);

        mgr.set_plugin_configuration(wasm, br#"{"IntroStartOffset":1.5}"#.to_vec())
            .await
            .expect("a WASM plugin's number takes a fraction");
        assert_eq!(read(wasm).await["IntroStartOffset"], 1.5);
    }

    /// The settings rounded are named sorted and once each, however many list
    /// elements held a fraction, and a whole `double` is read as the integer
    /// without being named.
    #[test]
    fn rounded_settings_are_named_once_each() {
        let defaults = serde_json::json!({"Rules": [{"Weight": 1}], "Delay": 0, "Whole": 0});
        let mut settings = serde_json::json!({
            "Rules": [{"Weight": 2.5}, {"Weight": 0.5}], "Delay": 0.5, "Whole": 3.0,
        });
        let (Some(defaults), Some(settings)) = (defaults.as_object(), settings.as_object_mut())
        else {
            unreachable!("objects")
        };
        assert_eq!(
            super::round_stored_fractions(defaults, settings),
            ["Delay", "Weight"]
        );
        assert_eq!(settings["Whole"], 3);
        assert!(settings["Whole"].is_i64());
    }

    /// A fraction v1.6.0 or v1.6.1 stored for a compiled-in plugin's `int`
    /// setting is read rounded to the nearest whole number, halves away from
    /// zero, at every depth (gl-2163). Every other setting reads as stored, the
    /// file is not rewritten, and each rounded setting is warned about once, by
    /// name. A WASM plugin's number reads as stored.
    #[tokio::test]
    async fn a_stored_fraction_in_an_int_setting_is_read_rounded() {
        let defaults = br#"{"IntroStartOffset":0,"IntroEndOffset":0,"Lower":0,"Whole":0,"Double":0.0,"Name":"a","Nested":{"Delay":8},"Rules":[{"Weight":1}]}"#;
        let stored = br#"{"IntroStartOffset":1.5,"IntroEndOffset":0.5,"Lower":-0.5,"Whole":15.0,"Double":1.5,"Name":"b","Nested":{"Delay":2.4},"Rules":[{"Weight":2.5},{"Weight":3.5}]}"#;
        let (compiled, wasm) = (Uuid::from_u128(0x2163), Uuid::from_u128(0x2164));
        let (mgr, _dir) = manager(vec![
            RegisteredPlugin::new(descriptor(compiled, "Compiled", true), None)
                .with_default_config(defaults.to_vec()),
            RegisteredPlugin::new(descriptor(wasm, "Wasm", true), None)
                .with_default_config(defaults.to_vec())
                .with_artifact(std::path::PathBuf::from("demo.wasm")),
        ]);
        for id in [compiled, wasm] {
            let path = mgr.config_path(id);
            std::fs::create_dir_all(path.parent().expect("dir")).expect("mkdir");
            std::fs::write(&path, stored).expect("write");
        }
        let read = |id| {
            let mgr = &mgr;
            async move {
                serde_json::from_slice::<serde_json::Value>(
                    &mgr.get_plugin_configuration(id).await.expect("read"),
                )
                .expect("json")
            }
        };
        let logs = crate::test_support::CapturedLogs::default();
        let (first, second, wasm_read) = {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .finish(),
            );
            (read(compiled).await, read(compiled).await, read(wasm).await)
        };
        let rounded = serde_json::json!({
            "IntroStartOffset": 2, "IntroEndOffset": 1, "Lower": -1, "Whole": 15, "Double": 1.5,
            "Name": "b", "Nested": {"Delay": 2}, "Rules": [{"Weight": 3}, {"Weight": 4}],
        });
        assert_eq!(first, rounded);
        assert_eq!(second, rounded);
        assert!(first["IntroStartOffset"].is_i64(), "{first}");
        assert!(first["Whole"].is_i64(), "{first}");
        assert_eq!(
            wasm_read,
            serde_json::from_slice::<serde_json::Value>(stored).unwrap()
        );
        assert_eq!(
            std::fs::read(mgr.config_path(compiled)).expect("read"),
            stored,
            "no file is rewritten"
        );
        let text = logs.text();
        for setting in [
            "IntroStartOffset",
            "IntroEndOffset",
            "Lower",
            "Delay",
            "Weight",
        ] {
            let warnings = text
                .lines()
                .filter(|line| line.contains(" WARN ") && line.contains(setting))
                .count();
            assert_eq!(warnings, 1, "{setting} warns once:\n{text}");
        }
        assert!(
            !text.contains("Whole") && !text.contains("Double") && !text.contains("Name"),
            "{text}"
        );
    }

    /// A plugin's private data (the Single Sign-On plugin's client secrets) is
    /// a private file beside its configuration that the configuration never
    /// returns, replaced whole.
    #[tokio::test]
    async fn private_data_is_a_private_file_the_configuration_never_returns() {
        let id = Uuid::from_u128(5);
        let (mgr, dir) = manager(vec![
            RegisteredPlugin::new(descriptor(id, "Demo", true), None)
                .with_default_config(br#"{"Providers":[]}"#.to_vec()),
        ]);
        assert_eq!(mgr.get_plugin_private_data(id).await.expect("read"), None);
        mgr.set_plugin_private_data(id, br#"{"Secret":"first-secret"}"#.to_vec())
            .await
            .expect("write");
        mgr.set_plugin_private_data(id, br#"{"Secret":"second-secret"}"#.to_vec())
            .await
            .expect("replace");
        assert_eq!(
            mgr.get_plugin_private_data(id).await.expect("read"),
            Some(br#"{"Secret":"second-secret"}"#.to_vec())
        );
        let config = mgr.get_plugin_configuration(id).await.expect("cfg");
        assert!(
            !String::from_utf8_lossy(&config).contains("secret"),
            "{config:?}"
        );

        let file = dir.path().join(id.to_string()).join("private.json");
        assert_eq!(
            std::fs::read(&file).expect("the file"),
            br#"{"Secret":"second-secret"}"#
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).expect("mode").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
        // Only the two files: no temporary file is left behind.
        let mut names: Vec<String> = std::fs::read_dir(file.parent().expect("dir"))
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["private.json"]);

        let unknown = Uuid::from_u128(6);
        assert!(matches!(
            mgr.get_plugin_private_data(unknown).await,
            Err(ServiceError::NotFound(_))
        ));
        assert!(matches!(
            mgr.set_plugin_private_data(unknown, b"{}".to_vec()).await,
            Err(ServiceError::NotFound(_))
        ));
    }

    /// The TMDb settings page saves its five image sizes, upstream's `string?`
    /// `PosterSize`/`BackdropSize`/`LogoSize`/`ProfileSize`/`StillSize`
    /// (`Tmdb/Configuration/PluginConfiguration.cs:106-126`), along with its
    /// cast counts, posted as strings; the save keeps them, and a size the page
    /// leaves unset reads back `null`.
    #[tokio::test]
    async fn the_tmdb_image_sizes_round_trip() {
        let tmdb = ferrofin_providers::builtin_plugins::TMDB;
        let (mgr, _dir) = manager(vec![
            RegisteredPlugin::new(descriptor(tmdb.id, tmdb.name, true), None)
                .with_default_config(tmdb.default_config.as_bytes().to_vec()),
        ]);
        // What `tmdb.config.html` posts: every input's `.value`, so the two
        // number inputs arrive as strings.
        let mut page: serde_json::Value =
            serde_json::from_str(tmdb.default_config).expect("defaults");
        page["MaxCastMembers"] = serde_json::json!("20");
        page["MaxCrewMembers"] = serde_json::json!("15");
        for (key, size) in [
            ("PosterSize", "w500"),
            ("BackdropSize", "w1280"),
            ("LogoSize", "w300"),
            ("ProfileSize", "h632"),
        ] {
            page[key] = serde_json::json!(size);
        }
        mgr.set_plugin_configuration(tmdb.id, serde_json::to_vec(&page).expect("body"))
            .await
            .expect("save");

        let saved: serde_json::Value =
            serde_json::from_slice(&mgr.get_plugin_configuration(tmdb.id).await.expect("read"))
                .expect("json");
        assert_eq!(saved["MaxCastMembers"], 20, "stored as the number");
        assert_eq!(saved["MaxCrewMembers"], 15);
        assert_eq!(saved["PosterSize"], "w500");
        assert_eq!(saved["BackdropSize"], "w1280");
        assert_eq!(saved["LogoSize"], "w300");
        assert_eq!(saved["ProfileSize"], "h632");
        assert!(
            saved["StillSize"].is_null(),
            "an unset size is null: {saved}"
        );
    }

    /// `JsonDefaults`' `JsonStringConverter` (v12.4
    /// `src/Jellyfin.Extensions/Json/Converters/JsonStringConverter.cs`) reads
    /// a number or a bool posted for a string field as the token's raw text,
    /// spelling kept; an object or an array there still throws.
    #[tokio::test]
    async fn a_string_field_reads_a_number_or_a_bool_as_its_text() {
        let id = Uuid::from_u128(0x774);
        let (mgr, _dir) = manager(vec![
            RegisteredPlugin::new(descriptor(id, "Demo", true), None).with_default_config(
                br#"{"Server":"https://musicbrainz.org","RateLimit":1}"#.to_vec(),
            ),
        ]);
        for posted in [
            "5",
            "1e3",
            "-0",
            "5.10",
            "12345678901234567890123",
            "true",
            "false",
        ] {
            // Spaced, which the raw text does not include.
            mgr.set_plugin_configuration(id, format!(r#"{{"Server": {posted} }}"#).into_bytes())
                .await
                .expect(posted);
            let saved: serde_json::Value =
                serde_json::from_slice(&mgr.get_plugin_configuration(id).await.expect("read"))
                    .expect("json");
            assert_eq!(saved["Server"], posted, "{posted} is stored as its text");
        }
        for posted in ["{}", "[]", r#"["a"]"#] {
            let err = mgr
                .set_plugin_configuration(id, format!(r#"{{"Server":{posted}}}"#).into_bytes())
                .await
                .unwrap_err();
            assert!(
                matches!(err, ServiceError::InvalidInput(_)),
                "{posted}: {err:?}"
            );
        }
    }

    /// A digest `state.json` cannot take is warned about: after a restart the
    /// published-version check no longer knows it.
    #[test]
    fn a_digest_that_cannot_be_saved_is_warned_about() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A file where the plugins directory should be fails every write.
        let not_a_dir = dir.path().join("plugins");
        std::fs::write(&not_a_dir, b"").expect("write");
        let mgr = FerrofinPluginManager::new(Vec::new(), not_a_dir);
        let logs = crate::test_support::CapturedLogs::default();
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .finish(),
            );
            mgr.record_installed_digest(Uuid::from_u128(7), "1.0.0", "ab".to_owned());
        }
        let text = logs.text();
        assert!(
            text.contains("WARN")
                && text.contains("could not save the installed artifact's digest"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn repositories_persist() {
        let (mgr, _dir) = manager(Vec::new());
        let repositories = mgr.get_repositories().await.expect("repos");
        assert!(repositories.is_empty(), "{repositories:?}");
        let repo = RepositoryInfo {
            name: Some("Main".to_owned()),
            url: Some("https://example.test/manifest.json".to_owned()),
            enabled: true,
        };
        mgr.set_repositories(vec![repo.clone()])
            .await
            .expect("set repos");
        assert_eq!(mgr.get_repositories().await.expect("repos"), vec![repo]);
    }

    // ── the package repositories live in the server configuration ───────

    /// An in-memory [`ServerConfigurationManager`], so a test can watch the
    /// document `/System/Configuration` serves.
    use ferrofin_traits::configuration::ServerConfigurationManager;

    struct MemConfig(std::sync::Mutex<ferrofin_model::configuration::ServerConfiguration>);

    impl MemConfig {
        fn new(repositories: Vec<RepositoryInfo>) -> std::sync::Arc<Self> {
            let config = ferrofin_model::configuration::ServerConfiguration {
                plugin_repositories: repositories,
                ..ferrofin_model::configuration::ServerConfiguration::default()
            };
            std::sync::Arc::new(Self(std::sync::Mutex::new(config)))
        }

        fn repositories(&self) -> Vec<RepositoryInfo> {
            self.0.lock().unwrap().plugin_repositories.clone()
        }
    }

    #[async_trait::async_trait]
    impl ServerConfigurationManager for MemConfig {
        fn application_paths(
            &self,
        ) -> std::sync::Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("not used by the plugin manager")
        }
        async fn configuration(
            &self,
        ) -> Result<std::sync::Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError>
        {
            Ok(std::sync::Arc::new(self.0.lock().unwrap().clone()))
        }
        async fn update_configuration(
            &self,
            configuration: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ServiceError> {
            *self.0.lock().unwrap() = configuration.clone();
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

    fn repo(name: &str, url: &str) -> RepositoryInfo {
        RepositoryInfo {
            name: Some(name.to_owned()),
            url: Some(url.to_owned()),
            enabled: true,
        }
    }

    /// `GET /Repositories` reads `ServerConfiguration.PluginRepositories` — the
    /// same single store `PackageController.GetRepositories` reads. Ferrofin used
    /// to keep a private list in `{config_dir}/plugins/state.json`, so the same
    /// process answered `/Repositories` with `[]` while its own
    /// `/System/Configuration` reported the seeded default feed.
    #[tokio::test]
    async fn repositories_are_read_from_the_server_configuration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = MemConfig::new(vec![repo("Jellyfin Stable", "https://example.test/m.json")]);
        let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf())
            .with_configuration(config.clone());
        assert_eq!(
            mgr.get_repositories().await.expect("repos"),
            vec![repo("Jellyfin Stable", "https://example.test/m.json")],
            "the seeded configuration default must be visible on /Repositories"
        );
    }

    /// `POST /Repositories` writes that same document, so `/System/Configuration`
    /// follows — the read-back that catches the two-store split.
    #[tokio::test]
    async fn set_repositories_is_visible_in_the_server_configuration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = MemConfig::new(Vec::new());
        let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf())
            .with_configuration(config.clone());
        mgr.set_repositories(vec![repo("Parity", "https://example.test/p.json")])
            .await
            .expect("set");
        assert_eq!(
            config.repositories(),
            vec![repo("Parity", "https://example.test/p.json")]
        );
        assert_eq!(
            mgr.get_repositories().await.expect("repos"),
            config.repositories()
        );
    }

    /// A `state.json` that does not parse starts the manager from empty state
    /// (the boot goes on), but its bytes are kept beside it rather than
    /// overwritten by the next save: they hold the enabled overrides and the
    /// version-immutability ledger.
    #[tokio::test]
    async fn a_corrupt_state_file_is_kept_aside() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("state.json"), b"{\"enabled\":{").unwrap();
        let id = Uuid::from_u128(7);
        let mgr = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(descriptor(id, "Demo", true), None)],
            dir.path().to_path_buf(),
        );
        mgr.disable_plugin(id).await.expect("disable");
        assert_eq!(
            std::fs::read(dir.path().join("state.json.corrupt")).unwrap(),
            b"{\"enabled\":{"
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("state.json")).unwrap()).unwrap();
        assert_eq!(saved["enabled"][id.to_string()], false);
    }

    /// A repository an admin added on the old build lived in `state.json`; the
    /// move to the single store must fold it in, not drop it.
    #[tokio::test]
    async fn legacy_state_json_repositories_migrate_into_the_configuration() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Write the old-shaped state.json directly.
        std::fs::write(
            dir.path().join("state.json"),
            br#"{"enabled":{},"repositories":[{"Name":"Legacy","Url":"https://legacy.test/m.json","Enabled":true}]}"#,
        )
        .unwrap();
        let config = MemConfig::new(vec![repo("Seeded", "https://seeded.test/m.json")]);
        let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf())
            .with_configuration(config.clone());

        let repos = mgr.get_repositories().await.expect("repos");
        assert_eq!(repos.len(), 2, "{repos:?}");
        assert!(repos.contains(&repo("Seeded", "https://seeded.test/m.json")));
        assert!(repos.contains(&repo("Legacy", "https://legacy.test/m.json")));
        // Idempotent: a second read does not re-add it.
        assert_eq!(mgr.get_repositories().await.expect("repos").len(), 2);
        // And the legacy list is cleared on disk.
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("state.json")).unwrap()).unwrap();
        assert_eq!(persisted["repositories"], serde_json::json!([]));
    }

    /// The repositories are one member of the server configuration: a save of
    /// another that lands while theirs waits for the save lock is kept, by
    /// `POST /Repositories` and by the one-shot move out of `state.json`.
    #[rstest::rstest]
    #[case::set(false)]
    #[case::migrated(true)]
    #[tokio::test]
    async fn saving_the_repositories_keeps_a_save_committed_first(#[case] legacy: bool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let added = repo("Added", "https://added.test/m.json");
        if legacy {
            std::fs::write(
                dir.path().join("state.json"),
                serde_json::json!({"enabled": {}, "repositories": [&added]}).to_string(),
            )
            .unwrap();
        }
        let config = std::sync::Arc::new(
            crate::configuration_manager::FerrofinServerConfigurationManager::load(
                crate::app_paths::test_paths(dir.path()),
            )
            .await
            .expect("load"),
        );
        let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf())
            .with_configuration(config.clone());
        let save = async {
            if legacy {
                mgr.get_repositories().await.map(drop)
            } else {
                mgr.set_repositories(vec![added.clone()]).await
            }
        };
        config
            .commit_ahead_of(save, |configuration| {
                configuration.server_name = "saved first".to_owned();
            })
            .await
            .expect("saved");
        let saved = config.snapshot();
        assert_eq!(saved.plugin_repositories.last(), Some(&added));
        assert_eq!(saved.server_name, "saved first");
    }

    #[tokio::test]
    async fn plugin_image_returned_when_present() {
        let id = Uuid::from_u128(5);
        let image = PluginImage {
            content_type: "image/png".to_owned(),
            source: PluginImageSource::Bytes(vec![1, 2, 3]),
        };
        let (mgr, _dir) = manager(vec![RegisteredPlugin::new(
            descriptor(id, "Demo", true),
            Some(image.clone()),
        )]);
        assert_eq!(mgr.plugin_image(id).await.expect("img"), Some(image));
        // has_image is normalized on the descriptor.
        assert!(
            mgr.get_plugin(id)
                .await
                .expect("get")
                .expect("some")
                .has_image
        );
    }
    // ── repository install/uninstall ────────────────────────────────────

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::system_manager::LifecycleController as _;

    /// A tiny loopback HTTP server: binds first (so the base URL can be
    /// embedded in responses), then answers each request with whatever raw
    /// bytes `respond(request)` returns, until dropped.
    fn raw_server(
        respond_for: impl FnOnce(&str) -> Box<dyn Fn(&str) -> Vec<u8> + Send>,
    ) -> (String, std::sync::mpsc::Sender<()>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let respond = respond_for(&format!("http://{addr}"));
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let _ = stream.write_all(&respond(&request));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), stop_tx)
    }

    /// An HTTP/1.1 200 response with a content-length header.
    fn http_ok(kind: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    /// The standard rig server: `manifest` at `/manifest.json`, `artifact`
    /// at `/plugin.wasm`.
    fn repo_server(
        manifest_for: impl FnOnce(&str) -> String,
        artifact: Vec<u8>,
    ) -> (String, std::sync::mpsc::Sender<()>) {
        raw_server(move |base| {
            let manifest = manifest_for(base);
            Box::new(move |request| {
                if request.contains("/plugin.wasm") {
                    http_ok("application/wasm", &artifact)
                } else {
                    http_ok("application/json", manifest.as_bytes())
                }
            })
        })
    }

    /// Serves one fixed JSON body at every path.
    fn manifest_server(body: String) -> (String, std::sync::mpsc::Sender<()>) {
        raw_server(move |_base| {
            Box::new(move |_request| http_ok("application/json", body.as_bytes()))
        })
    }

    /// A manager pointed at the given repository URLs through the single store.
    fn catalog_manager(
        dir: &tempfile::TempDir,
        plugins: Vec<RegisteredPlugin>,
        repos: Vec<RepositoryInfo>,
        application_version: &str,
    ) -> FerrofinPluginManager {
        FerrofinPluginManager::new(plugins, dir.path().to_path_buf())
            .with_configuration(MemConfig::new(repos))
            .with_application_version(application_version)
    }

    /// The regression that made the whole feature inert: a REAL manifest carries
    /// no `repositoryName`/`repositoryUrl` (the server stamps them after the
    /// fetch), so serde rejected the document and the catalogue was always empty.
    ///
    /// Every pre-existing fixture in this file hand-writes both keys, which is
    /// exactly why a green test suite never caught it — so this fixture
    /// deliberately omits them, as repo.jellyfin.org does.
    #[tokio::test]
    async fn manifest_without_server_stamped_fields_is_listed_and_stamped() {
        let (base, _stop) = manifest_server(
            r#"[{"name":"Bookshelf","description":"d","overview":"o","owner":"jellyfin",
                 "category":"Metadata","guid":"9c4e63f1-031b-4f25-988b-4f7d78a8b53e",
                 "versions":[{"version":"13.0.0.0","targetAbi":"10.11.0.0",
                              "sourceUrl":"https://x/y.zip","checksum":"abc",
                              "changelog":"-","timestamp":"2025-01-01T00:00:00Z"}]}]"#
                .to_owned(),
        );
        let dir = tempfile::tempdir().unwrap();
        let url = format!("{base}/manifest.json");
        let mgr = catalog_manager(&dir, Vec::new(), vec![repo("Stable", &url)], "10.11.8");

        let packages = mgr.list_packages().await.expect("packages");
        assert_eq!(packages.len(), 1, "{packages:?}");
        let version = &packages[0].versions[0];
        assert_eq!(version.repository_name, "Stable", "provenance is stamped");
        assert_eq!(version.repository_url, url);
        // `VersionNumber` is a C# getter — always on the wire.
        assert_eq!(version.version_number, "13.0.0.0");
    }

    /// `InstallationManager.GetPackages` drops a version whose `targetAbi` is
    /// above the application version, and `GetAvailablePackages` drops a package
    /// left with none. An UNPARSEABLE `targetAbi` falls back to `0.0.0.1` and is
    /// therefore KEPT — that fallback is what keeps Ferrofin's own
    /// `ferrofin:plugin@x.y.z` WASM entries listed.
    #[tokio::test]
    async fn target_abi_above_the_application_version_is_filtered_out() {
        let (base, _stop) = manifest_server(
            r#"[{"name":"Mixed","guid":"11111111-1111-1111-1111-111111111111","versions":[
                   {"version":"3.0.0.0","targetAbi":"10.11.9.0"},
                   {"version":"2.0.0.0","targetAbi":"10.11.0.0"},
                   {"version":"1.0.0.0","targetAbi":"ferrofin:plugin@0.5.0"}]},
                {"name":"AllTooNew","guid":"22222222-2222-2222-2222-222222222222","versions":[
                   {"version":"9.0.0.0","targetAbi":"12.0.0.0"}]}]"#
                .to_owned(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mgr = catalog_manager(
            &dir,
            Vec::new(),
            vec![repo("Stable", &format!("{base}/manifest.json"))],
            "10.11.8",
        );

        let packages = mgr.list_packages().await.expect("packages");
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            ["Mixed"],
            "a package with no compatible version is dropped"
        );
        let versions: Vec<&str> = packages[0]
            .versions
            .iter()
            .map(|v| v.version.as_str())
            .collect();
        assert_eq!(
            versions,
            ["2.0.0.0", "1.0.0.0"],
            "10.11.9.0 is above this server; an unparseable abi falls back to 0.0.0.1 and stays"
        );
    }

    /// `if (repository.Enabled && repository.Url is not null)` — a disabled
    /// repository is skipped BEFORE the fetch, not filtered out of the result.
    ///
    /// The assertion is that the disabled repository's server is never hit, which
    /// a body comparison cannot make: a disabled repository whose URL merely 404s
    /// produces exactly the same catalogue whether the flag is honoured or not.
    #[tokio::test]
    async fn a_disabled_repository_is_never_fetched() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let (disabled_base, _stop_disabled) = raw_server(move |_| {
            Box::new(move |_request| {
                counted.fetch_add(1, Ordering::SeqCst);
                http_ok(
                    "application/json",
                    br#"[{"name":"Poison","guid":"44444444-4444-4444-4444-444444444444",
                          "versions":[{"version":"9.0.0.0"}]}]"#,
                )
            })
        });
        let (enabled_base, _stop_enabled) = manifest_server(
            r#"[{"name":"Kept","guid":"55555555-5555-5555-5555-555555555555","versions":[
                   {"version":"1.0.0.0"}]}]"#
                .to_owned(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mgr = catalog_manager(
            &dir,
            Vec::new(),
            vec![
                repo("Enabled", &format!("{enabled_base}/manifest.json")),
                RepositoryInfo {
                    name: Some("Disabled".to_owned()),
                    url: Some(format!("{disabled_base}/manifest.json")),
                    enabled: false,
                },
            ],
            "10.11.8",
        );

        let packages = mgr.list_packages().await.expect("packages");
        assert_eq!(
            packages.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["Kept"],
            "the disabled repository contributed a package: {packages:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the disabled repository's URL was requested"
        );
    }

    /// "Where repositories have the same content, the details from the first is
    /// taken" — `GetAvailablePackages` merges a second repository's listing of
    /// the same guid into the existing entry (`MergeSortedList`) rather than
    /// emitting a duplicate package, which is what Ferrofin used to do.
    #[tokio::test]
    async fn same_package_in_two_repositories_merges_into_one_entry() {
        let (base_a, _stop_a) = manifest_server(
            r#"[{"name":"Dup","guid":"33333333-3333-3333-3333-333333333333","versions":[
                   {"version":"3.0.0.0"},{"version":"1.0.0.0"}]}]"#
                .to_owned(),
        );
        let (base_b, _stop_b) = manifest_server(
            r#"[{"name":"Dup","guid":"33333333-3333-3333-3333-333333333333","versions":[
                   {"version":"2.0.0.0"}]}]"#
                .to_owned(),
        );
        let dir = tempfile::tempdir().unwrap();
        let url_a = format!("{base_a}/manifest.json");
        let url_b = format!("{base_b}/manifest.json");
        let mgr = catalog_manager(
            &dir,
            Vec::new(),
            vec![repo("A", &url_a), repo("B", &url_b)],
            "10.11.8",
        );

        let packages = mgr.list_packages().await.expect("packages");
        assert_eq!(packages.len(), 1, "one entry per identity: {packages:?}");
        let versions: Vec<&str> = packages[0]
            .versions
            .iter()
            .map(|v| v.version.as_str())
            .collect();
        assert_eq!(
            versions,
            ["3.0.0.0", "2.0.0.0", "1.0.0.0"],
            "descending merge"
        );
        // Each version keeps the provenance of the repository it came from, which
        // the install path's repositoryUrl filter depends on.
        assert_eq!(packages[0].versions[1].repository_url, url_b);
        assert_eq!(packages[0].versions[0].repository_url, url_a);
    }

    /// `PackageController.GetPackages` returns `GetAvailablePackages()` and
    /// nothing else. A compiled-in extension is INSTALLED, not installable, so it
    /// must not appear in the catalogue — but the dashboard's plugin-detail page
    /// must still resolve it by name/guid through `FilterPackages`.
    #[tokio::test]
    async fn compiled_in_plugins_are_not_listed_but_are_resolvable() {
        let id = Uuid::from_u128(0x5EED);
        let dir = tempfile::tempdir().unwrap();
        let mgr = catalog_manager(
            &dir,
            vec![RegisteredPlugin::new(descriptor(id, "Demo", true), None)],
            Vec::new(),
            "10.11.8",
        );
        assert!(
            mgr.list_packages().await.expect("packages").is_empty(),
            "the catalogue advertises only installable packages"
        );
        let found = mgr
            .find_package(Some("Demo"), None)
            .await
            .expect("find")
            .expect("resolves by name");
        assert_eq!(found.owner, "Ferrofin (compiled-in)");
        assert_eq!(found.versions[0].version_number, "1.0.0");
        // …and by guid alone, ignoring a wrong name (FilterPackages: guid wins).
        let by_guid = mgr
            .find_package(Some("no-such-package"), Some(id))
            .await
            .expect("find")
            .expect("resolves by guid");
        assert_eq!(by_guid.name, "Demo");
    }

    /// `PackageController.IsBundledPlugin`: a plugin bundled with the server
    /// (`CanUninstall: false`, the in-tree providers) is published to no
    /// repository, so `GetPackageInfo` and `InstallPackage` answer not-found
    /// before any repository is fetched: by a non-empty guid, else by name. A
    /// compiled-in extension reports `CanUninstall: true` and still resolves.
    #[tokio::test]
    async fn bundled_plugins_are_not_found_without_fetching_a_repository() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let md5 = ferrofin_common::extensions::md5_hex(b"bytes");
        let (base, _stop) = raw_server(move |base| {
            // A repository that does list the bundled plugin's identity.
            let manifest = manifest_json(base, &md5, None, TEST_ABI);
            Box::new(move |_request| {
                counted.fetch_add(1, Ordering::SeqCst);
                http_ok("application/json", manifest.as_bytes())
            })
        });
        let extension = Uuid::from_u128(0x5EED);
        let state_dir = tempfile::tempdir().unwrap();
        let wasm_root = tempfile::tempdir().unwrap();
        let mgr = FerrofinPluginManager::new(
            vec![
                RegisteredPlugin::new(descriptor(PKG_ID, "HelloPkg", true), None).non_removable(),
                RegisteredPlugin::new(descriptor(extension, "Demo", true), None),
            ],
            state_dir.path().to_path_buf(),
        )
        .with_installer(
            wasm_root.path().join("plugins"),
            Arc::new(StubValidator {
                id: Ok(PKG_ID),
                abi: TEST_ABI,
            }),
            Arc::new(FlagLifecycle(AtomicBool::new(false))),
        );
        mgr.set_repositories(vec![repo("test", &format!("{base}/manifest.json"))])
            .await
            .unwrap();

        // By name (OrdinalIgnoreCase), by guid whatever the name, and by name
        // again when the guid is all zeros (`IsEmpty()`).
        for (name, guid) in [
            ("hellopkg", None),
            ("no-such-package", Some(PKG_ID)),
            ("HelloPkg", Some(Uuid::nil())),
        ] {
            assert!(
                mgr.find_package(Some(name), guid).await.unwrap().is_none(),
                "find_package({name}, {guid:?})"
            );
            let err = mgr
                .install_package(name, guid, None, None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, ServiceError::NotFound(_)),
                "install_package({name}, {guid:?}): {err}"
            );
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "no repository was contacted"
        );

        // A guid naming another plugin is not a bundled lookup, whatever the
        // name says; nor is a compiled-in extension, which still resolves.
        let found = mgr
            .find_package(Some("HelloPkg"), Some(extension))
            .await
            .unwrap()
            .expect("the extension resolves by guid");
        assert_eq!(found.owner, "Ferrofin (compiled-in)");
        assert!(hits.load(Ordering::SeqCst) > 0, "that lookup did fetch");
    }

    /// `FilterPackages`' two predicates are ALTERNATIVES and the guid wins; an
    /// all-zeros guid is `IsEmpty()` and falls through to the name.
    #[tokio::test]
    async fn find_package_matches_the_c_sharp_filter_semantics() {
        let (base, _stop) = manifest_server(
            r#"[{"name":"Alpha","guid":"44444444-4444-4444-4444-444444444444","versions":[{"version":"1.0.0.0"}]},
                {"name":"Beta","guid":"55555555-5555-5555-5555-555555555555","versions":[{"version":"1.0.0.0"}]}]"#
                .to_owned(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mgr = catalog_manager(
            &dir,
            Vec::new(),
            vec![repo("Stable", &format!("{base}/manifest.json"))],
            "10.11.8",
        );
        let beta = Uuid::parse_str("55555555-5555-5555-5555-555555555555").unwrap();

        // Name, case-insensitively.
        assert_eq!(
            mgr.find_package(Some("aLpHa"), None)
                .await
                .unwrap()
                .unwrap()
                .name,
            "Alpha"
        );
        // Guid wins outright — the name is ignored, not ANDed.
        assert_eq!(
            mgr.find_package(Some("Alpha"), Some(beta))
                .await
                .unwrap()
                .unwrap()
                .name,
            "Beta"
        );
        // An all-zeros guid is empty: fall through to the name.
        assert_eq!(
            mgr.find_package(Some("Alpha"), Some(Uuid::nil()))
                .await
                .unwrap()
                .unwrap()
                .name,
            "Alpha"
        );
        assert!(
            mgr.find_package(Some("nope"), None)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn dotnet_version_parsing_matches_version_try_parse() {
        assert_eq!(parse_dotnet_version("10.11.8", -1), Some([10, 11, 8, -1]));
        assert_eq!(parse_dotnet_version("1.2.3.4", -1), Some([1, 2, 3, 4]));
        // Version.TryParse needs 2-4 components, all non-negative integers.
        assert_eq!(parse_dotnet_version("1", -1), None);
        assert_eq!(parse_dotnet_version("1.2.3.4.5", -1), None);
        assert_eq!(parse_dotnet_version("-1.2", -1), None);
        assert_eq!(parse_dotnet_version("ferrofin:plugin@0.5.0", -1), None);
        assert_eq!(parse_dotnet_version("", -1), None);
        // .NET orders an omitted component below an explicit zero…
        assert!(
            parse_dotnet_version("10.11", -1).unwrap()
                < parse_dotnet_version("10.11.0", -1).unwrap()
        );
        // …but an ASSEMBLY version pads with zero, so 10.11.8 IS 10.11.8.0.
        assert_eq!(parse_dotnet_version("10.11.8", 0), Some([10, 11, 8, 0]));
    }

    /// The exact boundary that decides which manifest versions a client is
    /// offered. Measured against the 10.11.8 oracle on repo.jellyfin.org's live
    /// manifest: it lists every version whose `targetAbi` is `10.11.8.0`, and
    /// drops `10.11.9.0` / `12.0.0.0`.
    #[test]
    fn abi_compatibility_boundary_matches_the_10_11_8_oracle() {
        assert!(abi_is_compatible("10.11.8", Some("10.11.0.0")));
        // THE case: a plugin built for exactly this release. The application
        // version is an ASSEMBLY version (…, 0), so this is compatible; treating
        // it as Version.Parse("10.11.8") = (…, -1) drops it — which is the bug
        // this test was written for, after the oracle listed 9 such versions
        // Ferrofin did not.
        assert!(abi_is_compatible("10.11.8", Some("10.11.8.0")));
        assert!(!abi_is_compatible("10.11.8", Some("10.11.9.0")));
        assert!(!abi_is_compatible("10.11.8", Some("12.0.0.0")));
        assert!(
            abi_is_compatible("10.11.8", None),
            "unset falls back to 0.0.0.1"
        );
        assert!(
            abi_is_compatible("10.11.8", Some("ferrofin:plugin@0.5.0")),
            "an unparseable abi falls back to 0.0.0.1 and is KEPT"
        );
    }

    /// Validator stub: reports a fixed id (or an error).
    struct StubValidator {
        id: Result<Uuid, String>,
        abi: &'static str,
    }
    #[async_trait::async_trait]
    impl ferrofin_traits::plugins::PluginArtifactValidator for StubValidator {
        fn supported_abis(&self) -> &[&str] {
            std::slice::from_ref(&self.abi)
        }
        async fn validate(
            &self,
            _bytes: &[u8],
        ) -> Result<ferrofin_traits::plugins::ValidatedArtifact, ServiceError> {
            self.id
                .clone()
                .map(|id| ferrofin_traits::plugins::ValidatedArtifact {
                    id,
                    declared_egress: vec!["api.example.com".to_owned()],
                    access: Vec::new(),
                })
                .map_err(ServiceError::invalid_input)
        }
    }

    struct FlagLifecycle(AtomicBool);
    #[async_trait::async_trait]
    impl crate::system_manager::LifecycleController for FlagLifecycle {
        async fn stop(&self, _restart: bool) -> Result<(), ServiceError> {
            Ok(())
        }
        fn has_pending_restart(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
        fn mark_restart_required(&self) {
            self.0.store(true, Ordering::SeqCst);
        }
        fn is_shutting_down(&self) -> bool {
            false
        }
    }

    /// The ABI string the stub validator and the test manifests agree on —
    /// deliberately NOT the real `ferrofin_wasm::PLUGIN_ABI` (these tests
    /// prove "manifest must match whatever the validator says", not a
    /// specific version).
    const TEST_ABI: &str = "ferrofin:plugin@0.0.0-test";

    const PKG_ID: Uuid = Uuid::from_u128(0xABCD_EF01);

    fn manifest_json(base: &str, checksum: &str, sha256: Option<&str>, abi: &str) -> String {
        let sha = sha256.map_or(String::new(), |s| format!(r#""sha256":"{s}","#));
        format!(
            r#"[{{"name":"HelloPkg","description":"d","overview":"o","owner":"me","category":"General",
                "guid":"{PKG_ID}",
                "versions":[
                  {{"version":"0.9.0","targetAbi":"{abi}","sourceUrl":"{base}/plugin.wasm","checksum":"{checksum}",{sha}"repositoryName":"test","repositoryUrl":"{base}/manifest.json"}},
                  {{"version":"0.10.0","targetAbi":"{abi}","sourceUrl":"{base}/plugin.wasm","checksum":"{checksum}",{sha}"repositoryName":"test","repositoryUrl":"{base}/manifest.json"}}
                ]}}]"#
        )
    }

    struct InstallRig {
        mgr: FerrofinPluginManager,
        events: Arc<Published>,
        lifecycle: Arc<FlagLifecycle>,
        wasm_dir: std::path::PathBuf,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
        _stop: std::sync::mpsc::Sender<()>,
    }

    async fn install_rig(
        artifact: &[u8],
        sha256: Option<&str>,
        checksum: &str,
        abi: &str,
        validator_id: Result<Uuid, String>,
    ) -> InstallRig {
        let state_dir = tempfile::tempdir().unwrap();
        let wasm_root = tempfile::tempdir().unwrap();
        let wasm_dir = wasm_root.path().join("plugins");
        let (base, stop2) = repo_server(
            |base| manifest_json(base, checksum, sha256, abi),
            artifact.to_vec(),
        );
        let lifecycle = Arc::new(FlagLifecycle(AtomicBool::new(false)));
        let events = Arc::new(Published::default());
        let mgr = FerrofinPluginManager::new(Vec::new(), state_dir.path().to_path_buf())
            .with_installer(
                wasm_dir.clone(),
                Arc::new(StubValidator {
                    id: validator_id,
                    abi: TEST_ABI,
                }),
                lifecycle.clone(),
            )
            .with_events(Arc::clone(&events) as Arc<dyn ferrofin_traits::events::EventManager>);
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("test".to_owned()),
            url: Some(format!("{base}/manifest.json")),
            enabled: true,
        }])
        .await
        .unwrap();
        InstallRig {
            mgr,
            events,
            lifecycle,
            wasm_dir,
            _dirs: (state_dir, wasm_root),
            _stop: stop2,
        }
    }

    /// An install, one over it and the uninstall are announced (upstream's
    /// `PluginInstalledEventArgs`, `PluginUpdatedEventArgs` and
    /// `PluginUninstalledEventArgs`); a refused install is not.
    #[tokio::test]
    async fn what_becomes_of_a_plugin_is_announced() {
        let artifact = b"pretend-wasm-bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let rig = install_rig(&artifact, None, &md5, TEST_ABI, Ok(PKG_ID)).await;
        for (name, version) in [
            ("HelloPkg", Some("0.9.0")),
            ("NoSuchPkg", None),
            ("HelloPkg", None),
        ] {
            let installed = rig.mgr.install_package(name, None, version, None).await;
            assert_eq!(installed.is_ok(), name == "HelloPkg");
        }
        rig.mgr.remove_plugin(PKG_ID).await.expect("uninstall");

        let seen = rig.events.0.lock().unwrap();
        let seen: Vec<(&str, serde_json::Value)> = seen
            .iter()
            .map(|(event, payload)| (event.as_str(), serde_json::from_str(payload).unwrap()))
            .collect();
        let plugin = |version: &str| {
            serde_json::json!({
                "PluginId": PKG_ID, "Name": "HelloPkg", "Version": version,
            })
        };
        assert_eq!(
            seen,
            [
                (PLUGIN_INSTALLED, plugin("0.9.0")),
                (PLUGIN_UPDATED, plugin("0.10.0")),
                (PLUGIN_UNINSTALLED, plugin("0.10.0")),
            ]
        );
    }

    #[tokio::test]
    async fn install_downloads_verifies_stages_and_flags_restart() {
        let artifact = b"pretend-wasm-bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let rig = install_rig(&artifact, None, &md5, TEST_ABI, Ok(PKG_ID)).await;
        assert_eq!(rig.mgr.completed_installations(), Vec::new());

        rig.mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .expect("install succeeds");

        let staged = rig.wasm_dir.join(format!("{PKG_ID}.wasm"));
        assert_eq!(std::fs::read(&staged).unwrap(), artifact, "artifact staged");
        assert!(rig.lifecycle.has_pending_restart(), "restart flagged");
        // Recorded as `CompletedInstallations` (gl-1776): the newest version.
        let completed = rig.mgr.completed_installations();
        assert_eq!(completed.len(), 1, "{completed:?}");
        let installation = &completed[0];
        assert_eq!(installation.id, PKG_ID);
        assert_eq!(installation.name.as_deref(), Some("HelloPkg"));
        assert_eq!(installation.version.as_deref(), Some("0.10.0"));
        assert_eq!(installation.checksum.as_deref(), Some(md5.as_str()));
        assert!(
            installation
                .source_url
                .as_deref()
                .is_some_and(|url| url.ends_with("/plugin.wasm"))
        );
        assert_eq!(
            installation.package_info.as_ref().map(|p| p.id),
            Some(PKG_ID)
        );
        // Each later install adds its own entry, in install order.
        rig.mgr
            .install_package("HelloPkg", None, Some("0.9.0"), None)
            .await
            .expect("second install");
        let versions: Vec<String> = rig
            .mgr
            .completed_installations()
            .into_iter()
            .filter_map(|installation| installation.version)
            .collect();
        assert_eq!(versions, ["0.10.0", "0.9.0"]);
        // The validator-reported egress allowlist was recorded (upgrade
        // growth diffs against it).
        let persisted: serde_json::Value = serde_json::from_slice(
            &std::fs::read(rig.mgr.plugins_dir_for_test().join("state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            persisted["installed_egress"][PKG_ID.to_string()][0],
            "api.example.com",
            "declared egress persisted: {persisted}"
        );

        // Uninstall removes the staged file and re-flags restart — and the
        // egress record goes with it (a reinstall must not diff stale).
        rig.mgr.remove_plugin(PKG_ID).await.expect("uninstall");
        assert!(!staged.exists(), "artifact removed");
        let persisted: serde_json::Value = serde_json::from_slice(
            &std::fs::read(rig.mgr.plugins_dir_for_test().join("state.json")).unwrap(),
        )
        .unwrap();
        assert!(
            persisted["installed_egress"]
                .get(PKG_ID.to_string())
                .is_none(),
            "egress record cleared on uninstall: {persisted}"
        );
        // Unknown id after removal → NotFound (not in registry either).
        assert!(rig.mgr.remove_plugin(PKG_ID).await.is_err());
    }

    /// Uninstalling a loaded WASM plugin removes it now, as upstream's
    /// `RemovePlugin` drops it from the list: it is no longer listed or
    /// looked up, so the host stops running it whatever its descriptor
    /// default (an admin had disabled it), its segment cache goes too, and a
    /// second uninstall is a `404`, not "compiled-in".
    #[tokio::test]
    async fn an_uninstalled_wasm_plugin_is_gone_until_the_restart() {
        let rig = update_rig("0.9.0", true, false).await;
        // The cache is a directory, as `CachedMediaSegmentProvider` writes it:
        // one `{item}.json` per analysed item and the `producer.json` identity.
        let segments = rig.wasm_dir.join(format!("{PKG_ID}.segments"));
        std::fs::create_dir(&segments).unwrap();
        std::fs::write(segments.join(format!("{}.json", Uuid::new_v4())), b"[]").unwrap();
        std::fs::write(segments.join("producer.json"), format!("\"{PKG_ID}\"")).unwrap();
        let state_lock = rig.wasm_dir.join(format!("{PKG_ID}.state.lock"));
        std::fs::write(&state_lock, b"").unwrap();
        let listed = |plugins: Vec<PluginDescriptor>| plugins.iter().any(|d| d.id == PKG_ID);
        assert!(listed(rig.mgr.list_plugins().await.unwrap()));

        rig.mgr.remove_plugin(PKG_ID).await.expect("uninstall");
        assert!(
            rig.mgr.get_plugin(PKG_ID).await.unwrap().is_none(),
            "not re-enabled by its descriptor default"
        );
        assert!(!listed(rig.mgr.list_plugins().await.unwrap()));
        assert!(!segments.exists(), "segment cache removed");
        assert!(!state_lock.exists(), "state lock file removed");
        assert!(rig.lifecycle.has_pending_restart());
        // The disable is forgotten with it: a reinstall starts at its default.
        let persisted: serde_json::Value = serde_json::from_slice(
            &std::fs::read(rig.mgr.plugins_dir_for_test().join("state.json")).unwrap(),
        )
        .unwrap();
        assert!(
            persisted["enabled"].get(PKG_ID.to_string()).is_none(),
            "{persisted}"
        );
        assert!(matches!(
            rig.mgr.remove_plugin(PKG_ID).await,
            Err(ServiceError::NotFound(_))
        ));
    }

    /// gl-1653: an uninstall waits for a write to the plugin's files that has
    /// already started, then deletes what it wrote; every later write is
    /// refused, also once the same plugin is installed again, since the
    /// instance loaded at the start runs until the restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_uninstall_waits_for_a_started_file_write_and_refuses_later_ones() {
        let rig = Arc::new(update_rig("0.9.0", true, true).await);
        // An update uninstalls nothing: the running version still writes.
        rig.mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .expect("updated");
        assert!(rig.mgr.hold_plugin_files(PKG_ID).is_some());
        let artifact = rig.wasm_dir.join(format!("{PKG_ID}.wasm"));
        let state = rig.wasm_dir.join(format!("{PKG_ID}.state.json"));
        let (written, write_done) = std::sync::mpsc::channel();
        let writer = std::thread::spawn({
            let (rig, artifact, state) = (Arc::clone(&rig), artifact.clone(), state.clone());
            move || {
                let hold = rig.mgr.hold_plugin_files(PKG_ID).expect("installed");
                written.send(()).unwrap();
                // The uninstall is under way once the artifact is gone.
                while artifact.exists() {
                    std::thread::yield_now();
                }
                std::fs::write(&state, b"{}").unwrap();
                drop(hold);
            }
        });
        write_done.recv().unwrap();
        rig.mgr.remove_plugin(PKG_ID).await.expect("uninstall");
        writer.join().unwrap();
        assert!(!state.exists(), "the write in progress is deleted");
        assert!(rig.mgr.hold_plugin_files(PKG_ID).is_none());
        assert!(rig.mgr.hold_plugin_files(Uuid::nil()).is_some());
        assert!(matches!(
            rig.mgr
                .write_plugin_file(PKG_ID, &rig.mgr.config_path(PKG_ID), b"{}"),
            Err(ServiceError::NotFound(_))
        ));

        rig.mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .expect("installed again");
        assert!(rig.mgr.hold_plugin_files(PKG_ID).is_none());
    }

    /// What an uninstall cannot remove is logged with its path, and the
    /// uninstall goes on; a file that is not there is no failure.
    #[tokio::test]
    async fn an_uninstall_logs_the_stored_file_it_cannot_remove() {
        let rig = update_rig("0.9.0", true, true).await;
        // `remove_file` refuses a directory.
        let state = rig.wasm_dir.join(format!("{PKG_ID}.state.json"));
        std::fs::create_dir(&state).unwrap();
        let logs = crate::test_support::CapturedLogs::default();
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .finish(),
            );
            rig.mgr.remove_plugin(PKG_ID).await.expect("uninstall");
        }
        let logs = logs.text();
        assert!(logs.contains("could not remove"), "{logs}");
        assert!(logs.contains(&state.display().to_string()), "{logs}");
        assert!(!logs.contains("state.lock"), "{logs}");
        assert!(rig.mgr.get_plugin(PKG_ID).await.unwrap().is_none());
    }

    /// Uninstalling a WASM plugin forgets the items the analysis pass offered
    /// it (and only it), as it removes the plugin's state file, so the plugin
    /// installed again is offered the whole library. A store that fails does
    /// not fail the uninstall.
    #[tokio::test]
    async fn an_uninstall_forgets_the_items_offered_to_the_plugin() {
        use crate::plugin_offered_item_repository::FerrofinPluginOfferedItemStore;
        use ferrofin_traits::persistence::{ItemPersistenceService, ItemRepository};
        use ferrofin_traits::plugins::PluginOfferedItemStore;
        let db = crate::test_support::test_db().await;
        let item = Uuid::from_u128(0x0FFE);
        crate::FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[ferrofin_db::entities::base_items::BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(item),
                type_: crate::item_type_lookup::stored_type_name(
                    ferrofin_model::data::BaseItemKind::Movie,
                )
                .expect("movie")
                .to_owned(),
                ..Default::default()
            }])
            .await
            .expect("item");
        let store = Arc::new(FerrofinPluginOfferedItemStore::new(db.clone()));
        let other = Uuid::from_u128(0x0123);
        for plugin in [PKG_ID, other] {
            store.mark_offered(plugin, &[item]).await.expect("offered");
        }
        let mut rig = update_rig("0.9.0", true, true).await;
        rig.mgr = rig.mgr.with_offered_items(store.clone());

        rig.mgr.remove_plugin(PKG_ID).await.expect("uninstall");
        let repository = crate::FerrofinItemRepository::new(
            db.clone(),
            Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );
        let not_offered = |plugin| ferrofin_traits::options::InternalItemsQuery {
            include_item_types: vec![ferrofin_model::data::BaseItemKind::Movie],
            not_offered_to_plugin: Some(plugin),
            ..ferrofin_traits::options::InternalItemsQuery::default()
        };
        assert_eq!(
            repository.get_item_ids(&not_offered(PKG_ID)).await.unwrap(),
            [item],
            "forgotten: offered again"
        );
        assert_eq!(
            repository.get_item_ids(&not_offered(other)).await.unwrap(),
            Vec::<Uuid>::new(),
            "the other plugin's offers stay"
        );

        let mut rig = update_rig("0.9.0", true, true).await;
        rig.mgr = rig.mgr.with_offered_items(store);
        db.close().await;
        rig.mgr
            .remove_plugin(PKG_ID)
            .await
            .expect("uninstalled even when the store fails");
    }

    /// A plugin dropped in by hand under its own file name (the documented
    /// air-gapped install) is uninstalled by that file, not a guessed
    /// `{id}.wasm`.
    #[tokio::test]
    async fn a_hand_dropped_wasm_plugin_is_uninstalled_by_its_own_file() {
        let mut rig = update_rig("0.9.0", false, true).await;
        std::fs::create_dir_all(&rig.wasm_dir).unwrap();
        let dropped = rig.wasm_dir.join("myplugin.wasm");
        std::fs::write(&dropped, b"component").unwrap();
        rig.mgr = FerrofinPluginManager::new(
            vec![
                RegisteredPlugin::new(descriptor(PKG_ID, "HelloPkg", true), None)
                    .with_artifact(dropped.clone()),
            ],
            rig.mgr.plugins_dir_for_test().to_path_buf(),
        )
        .with_installer(
            rig.wasm_dir.clone(),
            Arc::new(StubValidator {
                id: Ok(PKG_ID),
                abi: TEST_ABI,
            }),
            rig.lifecycle.clone(),
        );

        rig.mgr.remove_plugin(PKG_ID).await.expect("uninstall");
        assert!(!dropped.exists(), "its own file removed");
        assert!(rig.mgr.get_plugin(PKG_ID).await.unwrap().is_none());
    }

    /// Builds an install rig whose registry already knows `PKG_ID` at
    /// `installed_version`, optionally with its artifact staged on disk (a
    /// runtime-installed WASM plugin) and optionally disabled.
    async fn update_rig(installed_version: &str, staged: bool, enabled: bool) -> InstallRig {
        let artifact = b"bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let mut rig = install_rig(&artifact, None, &md5, TEST_ABI, Ok(PKG_ID)).await;
        let mut d = descriptor(PKG_ID, "HelloPkg", enabled);
        d.version = installed_version.to_owned();
        rig.mgr = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(d, None)],
            rig.mgr.plugins_dir_for_test().to_path_buf(),
        )
        .with_installer(
            rig.wasm_dir.clone(),
            Arc::new(StubValidator {
                id: Ok(PKG_ID),
                abi: TEST_ABI,
            }),
            rig.lifecycle.clone(),
        );
        if staged {
            std::fs::create_dir_all(&rig.wasm_dir).unwrap();
            std::fs::write(rig.wasm_dir.join(format!("{PKG_ID}.wasm")), b"staged").unwrap();
        }
        rig
    }

    #[tokio::test]
    async fn available_updates_offer_the_newest_compatible_version_for_staged_plugins() {
        // Installed 0.9.0, catalog has 0.9.0 + 0.10.0 → the newer one is offered.
        let rig = update_rig("0.9.0", true, true).await;
        let updates = rig.mgr.available_plugin_updates().await.expect("updates");
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].id, PKG_ID);
        assert_eq!(updates[0].name, "HelloPkg");
        assert_eq!(updates[0].installed_version, "0.9.0");
        assert_eq!(updates[0].version, "0.10.0");

        // Already on the newest catalog version → nothing to do.
        let rig = update_rig("0.10.0", true, true).await;
        let available_plugin_updates = rig.mgr.available_plugin_updates().await.expect("updates");
        assert!(
            available_plugin_updates.is_empty(),
            "{available_plugin_updates:?}"
        );

        // A compiled-in extension (no staged artifact) is never offered an
        // update — `install_package` refuses its id outright.
        let rig = update_rig("0.9.0", false, true).await;
        let available_plugin_updates = rig.mgr.available_plugin_updates().await.expect("updates");
        assert!(
            available_plugin_updates.is_empty(),
            "{available_plugin_updates:?}"
        );

        // A disabled plugin is skipped, matching upstream's gate.
        let rig = update_rig("0.9.0", true, false).await;
        let available_plugin_updates = rig.mgr.available_plugin_updates().await.expect("updates");
        assert!(
            available_plugin_updates.is_empty(),
            "{available_plugin_updates:?}"
        );
    }

    #[tokio::test]
    async fn available_updates_refuse_wrong_abi_stale_repeats_and_a_disarmed_installer() {
        // A catalog that only offers versions built against another server's
        // plugin ABI is no update at all.
        let artifact = b"bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let mut rig = install_rig(&artifact, None, &md5, "ferrofin:plugin@9.9.9", Ok(PKG_ID)).await;
        let mut d = descriptor(PKG_ID, "HelloPkg", true);
        d.version = "0.9.0".to_owned();
        rig.mgr = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(d.clone(), None)],
            rig.mgr.plugins_dir_for_test().to_path_buf(),
        )
        .with_installer(
            rig.wasm_dir.clone(),
            Arc::new(StubValidator {
                id: Ok(PKG_ID),
                abi: TEST_ABI,
            }),
            rig.lifecycle.clone(),
        );
        std::fs::create_dir_all(&rig.wasm_dir).unwrap();
        std::fs::write(rig.wasm_dir.join(format!("{PKG_ID}.wasm")), b"staged").unwrap();
        assert!(
            rig.mgr
                .available_plugin_updates()
                .await
                .expect("updates")
                .is_empty(),
            "a version targeting another ABI is never offered"
        );

        // A version already staged in this data directory is waiting for the
        // activating restart, so it must not be downloaded and staged again on
        // every run.
        let rig = update_rig("0.9.0", true, true).await;
        rig.mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .expect("install the update");
        assert!(
            rig.mgr
                .available_plugin_updates()
                .await
                .expect("updates")
                .is_empty(),
            "an already-staged version is not offered again"
        );

        // Without an installer armed nothing here is installable, so the task
        // must not even reach the network.
        let dir = tempfile::tempdir().expect("tempdir");
        let bare = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(d, None)],
            dir.path().to_path_buf(),
        );
        let available_plugin_updates = bare.available_plugin_updates().await.expect("updates");
        assert!(
            available_plugin_updates.is_empty(),
            "{available_plugin_updates:?}"
        );
    }

    #[tokio::test]
    async fn a_second_repository_can_publish_the_update_and_the_install_follows_it() {
        // Two repositories list the same plugin; only the second has the newer
        // release. The offered version must come from that repository AND the
        // install must resolve the same entry — resolving "the first catalog
        // entry with this id" would look for the version in the wrong
        // repository and fail forever.
        let artifact = b"newer-bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let (old_base, _stop_old) = repo_server(
            |base| {
                format!(
                    r#"[{{"name":"HelloPkg","description":"d","overview":"o","owner":"me","category":"General",
                    "guid":"{PKG_ID}",
                    "versions":[
                      {{"version":"0.9.0","targetAbi":"{TEST_ABI}","sourceUrl":"{base}/plugin.wasm","checksum":"deadbeef","repositoryName":"old","repositoryUrl":"{base}/manifest.json"}}
                    ]}}]"#
                )
            },
            b"old-bytes".to_vec(),
        );
        let (new_base, _stop_new) = repo_server(
            move |base| {
                format!(
                    r#"[{{"name":"HelloPkg","description":"d","overview":"o","owner":"me","category":"General",
                    "guid":"{PKG_ID}",
                    "versions":[
                      {{"version":"1.2.0","targetAbi":"{TEST_ABI}","sourceUrl":"{base}/plugin.wasm","checksum":"{md5}","repositoryName":"new","repositoryUrl":"{base}/manifest.json"}}
                    ]}}]"#
                )
            },
            artifact.clone(),
        );

        let state_dir = tempfile::tempdir().unwrap();
        let wasm_root = tempfile::tempdir().unwrap();
        let wasm_dir = wasm_root.path().join("plugins");
        std::fs::create_dir_all(&wasm_dir).unwrap();
        std::fs::write(wasm_dir.join(format!("{PKG_ID}.wasm")), b"staged").unwrap();
        let mut installed = descriptor(PKG_ID, "HelloPkg", true);
        installed.version = "0.9.0".to_owned();
        let mgr = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(installed, None)],
            state_dir.path().to_path_buf(),
        )
        .with_installer(
            wasm_dir.clone(),
            Arc::new(StubValidator {
                id: Ok(PKG_ID),
                abi: TEST_ABI,
            }),
            Arc::new(FlagLifecycle(AtomicBool::new(false))),
        );
        mgr.set_repositories(vec![
            RepositoryInfo {
                name: Some("old".to_owned()),
                url: Some(format!("{old_base}/manifest.json")),
                enabled: true,
            },
            RepositoryInfo {
                name: Some("new".to_owned()),
                url: Some(format!("{new_base}/manifest.json")),
                enabled: true,
            },
        ])
        .await
        .unwrap();

        let updates = mgr.available_plugin_updates().await.expect("updates");
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].version, "1.2.0");
        assert_eq!(
            updates[0].repository_url.as_deref(),
            Some(format!("{new_base}/manifest.json").as_str()),
            "the offer carries the repository that published it"
        );

        mgr.install_package(
            &updates[0].name,
            Some(updates[0].id),
            Some(&updates[0].version),
            updates[0].repository_url.as_deref(),
        )
        .await
        .expect("the pinned repository resolves");
        assert_eq!(
            std::fs::read(wasm_dir.join(format!("{PKG_ID}.wasm"))).unwrap(),
            artifact,
            "the second repository's artifact was staged"
        );
    }

    #[tokio::test]
    async fn no_updatable_plugin_means_no_repository_traffic() {
        // The common deployment has only compiled-in extensions. Fetching every
        // repository at boot and every 24 h to produce an empty list is pure
        // cost, so the eligible set is computed before any request goes out.
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let (base, _stop) = raw_server(move |_| {
            Box::new(move |_request| {
                counted.fetch_add(1, Ordering::SeqCst);
                http_ok("application/json", b"[]")
            })
        });

        let state_dir = tempfile::tempdir().unwrap();
        let wasm_root = tempfile::tempdir().unwrap();
        // A registered plugin with NO staged artifact — i.e. a compiled-in one.
        let mgr = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(
                descriptor(PKG_ID, "Compiled In", true),
                None,
            )],
            state_dir.path().to_path_buf(),
        )
        .with_installer(
            wasm_root.path().join("plugins"),
            Arc::new(StubValidator {
                id: Ok(PKG_ID),
                abi: TEST_ABI,
            }),
            Arc::new(FlagLifecycle(AtomicBool::new(false))),
        );
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("test".to_owned()),
            url: Some(format!("{base}/manifest.json")),
            enabled: true,
        }])
        .await
        .unwrap();

        let available_plugin_updates = mgr.available_plugin_updates().await.expect("updates");
        assert!(
            available_plugin_updates.is_empty(),
            "{available_plugin_updates:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "no repository was contacted"
        );
    }

    #[tokio::test]
    async fn install_resolves_by_guid_and_prefers_numerically_newest() {
        let artifact = b"bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let rig = install_rig(&artifact, None, &md5, TEST_ABI, Ok(PKG_ID)).await;
        // Wrong name + right guid still resolves (guid wins).
        rig.mgr
            .install_package("totally-wrong-name", Some(PKG_ID), None, None)
            .await
            .expect("guid resolution");
        // 0.10.0 beats 0.9.0 numerically (would lose lexicographically).
        assert_eq!(
            super::version_sort_key("0.10.0").0,
            vec![0, 10, 0],
            "numeric key"
        );
        assert!(super::version_sort_key("0.10.0") > super::version_sort_key("0.9.0"));
    }

    #[tokio::test]
    async fn install_rejections_cover_every_gate() {
        let artifact = b"bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);

        // Checksum mismatch.
        let rig = install_rig(&artifact, None, "00000000", TEST_ABI, Ok(PKG_ID)).await;
        let err = rig
            .mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
        assert!(!rig.lifecycle.has_pending_restart());
        assert_eq!(
            rig.mgr.completed_installations(),
            Vec::new(),
            "a failed install is not completed"
        );

        // sha256 preferred over (correct) md5 — and mismatching.
        let rig = install_rig(&artifact, Some("deadbeef"), &md5, TEST_ABI, Ok(PKG_ID)).await;
        let err = rig
            .mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("sha256 mismatch"), "{err}");

        // No WASM plugin: a .NET one, which its repository lists for Jellyfin.
        let rig = install_rig(&artifact, None, &md5, "10.11.0.0", Ok(PKG_ID)).await;
        let err = rig
            .mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("targets ABI"), "{err}");

        // Validator says the artifact is bogus.
        let rig = install_rig(
            &artifact,
            None,
            &md5,
            TEST_ABI,
            Err("not a component".to_owned()),
        )
        .await;
        let err = rig
            .mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a component"), "{err}");

        // Identity mismatch: artifact reports a different id than the catalog.
        let rig = install_rig(&artifact, None, &md5, TEST_ABI, Ok(Uuid::from_u128(7))).await;
        let err = rig
            .mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("refusing"), "{err}");

        // Unknown package.
        let rig = install_rig(&artifact, None, &md5, TEST_ABI, Ok(PKG_ID)).await;
        let err = rig
            .mgr
            .install_package("NoSuchPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("package"), "{err}");

        // Installer not armed at all.
        let dir = tempfile::tempdir().unwrap();
        let bare = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf());
        let err = bare
            .install_package("x", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not available"), "{err}");
    }

    #[test]
    fn https_is_required_except_loopback() {
        assert!(super::require_https("https://example.com/p.wasm", false).is_ok());
        assert!(super::require_https("http://127.0.0.1:9/p.wasm", true).is_ok());
        assert!(super::require_https("http://localhost:9/p.wasm", true).is_ok());
        assert!(super::require_https("http://[::1]:9/p.wasm", true).is_ok());
        assert!(super::require_https("http://example.com/p.wasm", true).is_err());
        assert!(super::require_https("http://192.168.1.10/p.wasm", true).is_err());
        assert!(super::require_https("ftp://example.com/p.wasm", true).is_err());
        // The exemption is opt-in (granted only by an admin-configured
        // loopback repository) — a remote manifest pointing sourceUrl at
        // localhost gets refused.
        assert!(super::require_https("http://127.0.0.1:9/p.wasm", false).is_err());
        assert!(super::require_https("http://localhost:9/p.wasm", false).is_err());
    }

    #[test]
    fn prerelease_sorts_below_its_release() {
        assert!(super::version_sort_key("1.0.0") > super::version_sort_key("1.0.0-rc1"));
        assert!(super::version_sort_key("1.0.1-rc1") > super::version_sort_key("1.0.0"));
        assert!(super::version_sort_key("0.10.0") > super::version_sort_key("0.9.9"));
    }

    #[tokio::test]
    async fn download_cap_enforced_on_streamed_bytes_not_content_length() {
        // The server omits content-length entirely (body ends at EOF), so
        // only the running streamed count can enforce the cap.
        let artifact = vec![0u8; 2 * 1024 * 1024];
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let state_dir = tempfile::tempdir().unwrap();
        let wasm_root = tempfile::tempdir().unwrap();
        let (base, _stop) = raw_server(|base| {
            let manifest = manifest_json(base, &md5, None, TEST_ABI);
            Box::new(move |request| {
                if request.contains("/plugin.wasm") {
                    let mut out =
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/wasm\r\nconnection: close\r\n\r\n"
                            .to_vec();
                    out.extend_from_slice(&vec![0u8; 2 * 1024 * 1024]);
                    out
                } else {
                    http_ok("application/json", manifest.as_bytes())
                }
            })
        });
        let mgr = FerrofinPluginManager::new(Vec::new(), state_dir.path().to_path_buf())
            .with_installer(
                wasm_root.path().join("plugins"),
                Arc::new(StubValidator {
                    id: Ok(PKG_ID),
                    abi: TEST_ABI,
                }),
                Arc::new(FlagLifecycle(AtomicBool::new(false))),
            )
            .with_download_cap_mb(Some(1));
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("test".to_owned()),
            url: Some(format!("{base}/manifest.json")),
            enabled: true,
        }])
        .await
        .unwrap();
        let err = mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
    }

    #[tokio::test]
    async fn insecure_redirects_are_refused() {
        // The artifact endpoint 302s to a cleartext non-loopback host; the
        // per-hop redirect policy must refuse to follow it.
        let artifact = b"bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let state_dir = tempfile::tempdir().unwrap();
        let wasm_root = tempfile::tempdir().unwrap();
        let (base, _stop) = raw_server(|base| {
            let manifest = manifest_json(base, &md5, None, TEST_ABI);
            Box::new(move |request| {
                if request.contains("/plugin.wasm") {
                    b"HTTP/1.1 302 Found\r\nlocation: http://192.0.2.1/evil.wasm\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_vec()
                } else {
                    http_ok("application/json", manifest.as_bytes())
                }
            })
        });
        let mgr = FerrofinPluginManager::new(Vec::new(), state_dir.path().to_path_buf())
            .with_installer(
                wasm_root.path().join("plugins"),
                Arc::new(StubValidator {
                    id: Ok(PKG_ID),
                    abi: TEST_ABI,
                }),
                Arc::new(FlagLifecycle(AtomicBool::new(false))),
            );
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("test".to_owned()),
            url: Some(format!("{base}/manifest.json")),
            enabled: true,
        }])
        .await
        .unwrap();
        let err = mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("redirect"), "{err}");
    }

    /// A get-only C# property is in every read of the configuration, computed
    /// from what is stored, and a save ignores it, as `System.Text.Json` does
    /// (ListenBrainz's `AlgorithmString`, measured on a stock 12.4: a posted
    /// `"zzz"` reads back as the chosen algorithm's string).
    #[tokio::test]
    async fn a_config_view_computes_members_a_save_ignores() {
        fn view(config: &mut serde_json::Map<String, serde_json::Value>) {
            let doubled = config["Size"].as_i64().unwrap_or(0) * 2;
            config.insert("Doubled".to_owned(), doubled.into());
        }
        let plugin = RegisteredPlugin::new(descriptor(PKG_ID, "Viewed", true), None)
            .with_default_config(br#"{"Size":1}"#.to_vec())
            .with_config_view(view);
        let (mgr, _dir) = manager(vec![plugin]);
        let read = |bytes: Vec<u8>| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
        assert_eq!(
            read(mgr.get_plugin_configuration(PKG_ID).await.unwrap()),
            serde_json::json!({"Size": 1, "Doubled": 2})
        );
        mgr.set_plugin_configuration(PKG_ID, br#"{"Size":5,"Doubled":99}"#.to_vec())
            .await
            .unwrap();
        assert_eq!(
            read(mgr.get_plugin_configuration(PKG_ID).await.unwrap()),
            serde_json::json!({"Size": 5, "Doubled": 10})
        );
    }

    /// A save hook changes what a save stores; a read overlays the stored
    /// document on the defaults as before.
    #[tokio::test]
    async fn a_config_save_hook_changes_what_a_save_stores() {
        fn save(config: &mut serde_json::Map<String, serde_json::Value>) {
            config.remove("Hidden");
        }
        let plugin = RegisteredPlugin::new(descriptor(PKG_ID, "Saved", true), None)
            .with_default_config(br#"{"Size":1,"Hidden":""}"#.to_vec())
            .with_config_save(save);
        let (mgr, dir) = manager(vec![plugin]);
        let read = |bytes: Vec<u8>| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
        mgr.set_plugin_configuration(PKG_ID, br#"{"Size":5,"Hidden":"kept-out"}"#.to_vec())
            .await
            .unwrap();
        let stored =
            std::fs::read_to_string(dir.path().join(PKG_ID.to_string()).join("config.json"))
                .unwrap();
        assert!(!stored.contains("Hidden"), "{stored}");
        assert_eq!(
            read(mgr.get_plugin_configuration(PKG_ID).await.unwrap()),
            serde_json::json!({"Size": 5, "Hidden": ""})
        );
    }

    /// A page served with the type its resource has, not its name's
    /// (ListenBrainz's notice: `NOTICE.md`, named `…Notice`).
    #[tokio::test]
    async fn a_configuration_page_keeps_its_declared_type() {
        let plugin = RegisteredPlugin::new(descriptor(PKG_ID, "Paged", true), None)
            .with_config_page(super::PluginConfigPage {
                name: "PagedNotice".to_owned(),
                bytes: b"# Notice".to_vec(),
                enable_in_main_menu: false,
                content_type: Some("text/markdown"),
                display_name: None,
                menu_icon: None,
            });
        let (mgr, _dir) = manager(vec![plugin]);
        let page = mgr
            .get_configuration_page("pagednotice")
            .await
            .unwrap()
            .expect("page");
        assert_eq!(page.content_type, Some("text/markdown"));
        assert_eq!(page.bytes, b"# Notice");
    }

    /// `ConfigurationPageInfo`'s constructor: the page's icon as it is, and
    /// its display name unless blank, then the plugin's name.
    #[rstest::rstest]
    #[case::named(Some("JS Injector"), "JS Injector")]
    #[case::none(None, "Paged")]
    #[case::empty(Some(""), "Paged")]
    #[case::blank(Some("  "), "Paged")]
    #[tokio::test]
    async fn a_listed_page_takes_its_display_name_unless_blank(
        #[case] display_name: Option<&str>,
        #[case] listed: &str,
    ) {
        let plugin = RegisteredPlugin::new(descriptor(PKG_ID, "Paged", true), None)
            .with_config_page(super::PluginConfigPage {
                name: "paged-settings".to_owned(),
                bytes: b"x".to_vec(),
                enable_in_main_menu: true,
                content_type: None,
                display_name: display_name.map(str::to_owned),
                menu_icon: Some("code".to_owned()),
            });
        let (mgr, _dir) = manager(vec![plugin]);
        let pages = mgr.get_configuration_pages().await.unwrap();
        assert_eq!(pages[0].display_name.as_deref(), Some(listed));
        assert_eq!(pages[0].menu_icon.as_deref(), Some("code"));
    }

    #[tokio::test]
    async fn disabled_plugins_hide_their_configuration_pages() {
        let plugin = RegisteredPlugin::new(descriptor(PKG_ID, "Paged", true), None)
            .with_config_page(super::PluginConfigPage {
                name: "paged-settings".to_owned(),
                bytes: b"<div data-role=\"page\">x</div>".to_vec(),
                enable_in_main_menu: false,
                content_type: None,
                display_name: None,
                menu_icon: None,
            });
        let (mgr, _dir) = manager(vec![plugin]);
        // Enabled: listed and fetchable.
        assert_eq!(mgr.get_configuration_pages().await.unwrap().len(), 1);
        assert!(
            mgr.get_configuration_page("PAGED-SETTINGS")
                .await
                .unwrap()
                .is_some(),
            "case-insensitive fetch while enabled"
        );
        // Disabled: gone from discovery AND from the (unauthenticated)
        // content endpoint — Disable must disarm the browser-side surface.
        mgr.disable_plugin(PKG_ID).await.unwrap();
        let configuration_pages = mgr.get_configuration_pages().await.unwrap();
        assert!(configuration_pages.is_empty(), "{configuration_pages:?}");
        assert!(
            mgr.get_configuration_page("paged-settings")
                .await
                .unwrap()
                .is_none()
        );
        // Re-enabled: back.
        mgr.enable_plugin(PKG_ID).await.unwrap();
        assert_eq!(mgr.get_configuration_pages().await.unwrap().len(), 1);
    }

    #[test]
    fn merge_registrations_enforces_both_identifier_namespaces() {
        let page = |name: &str| super::PluginConfigPage {
            name: name.to_owned(),
            bytes: b"x".to_vec(),
            enable_in_main_menu: false,
            content_type: None,
            display_name: None,
            menu_icon: None,
        };
        let base_id = Uuid::from_u128(1);
        let mut registered = vec![
            RegisteredPlugin::new(descriptor(base_id, "Compiled", true), None)
                .with_config_page(page("introskipper")),
        ];
        let incoming = vec![
            // Same id as a compiled-in plugin: skipped whole.
            RegisteredPlugin::new(descriptor(base_id, "Squatter", true), None),
            // Page name collides with a compiled-in page (case-insensitively):
            // the plugin survives, the page is dropped.
            RegisteredPlugin::new(descriptor(Uuid::from_u128(2), "PageSquat", true), None)
                .with_config_page(page("IntroSkipper"))
                .with_config_page(page("pagesquat-own")),
            // Claims the previous incoming plugin's page name: later loses.
            RegisteredPlugin::new(descriptor(Uuid::from_u128(3), "Later", true), None)
                .with_config_page(page("pagesquat-own")),
            // Reuses an INCOMING plugin's id: the rule holds within the
            // incoming batch too, not just against the pre-existing registry.
            RegisteredPlugin::new(descriptor(Uuid::from_u128(2), "IncomingDup", true), None),
        ];
        super::merge_plugin_registrations(&mut registered, incoming);
        let ids: Vec<Uuid> = registered.iter().map(|p| p.descriptor.id).collect();
        assert_eq!(
            ids,
            vec![base_id, Uuid::from_u128(2), Uuid::from_u128(3)],
            "both id squatters skipped (vs registry AND within the batch), others kept"
        );
        assert_eq!(
            registered[1].config_pages.len(),
            1,
            "colliding page dropped"
        );
        assert_eq!(registered[1].config_pages[0].name, "pagesquat-own");
        assert!(
            registered[2].config_pages.is_empty(),
            "later claimant of a taken name loses the page, keeps the plugin"
        );
    }

    #[tokio::test]
    async fn reinstalling_a_known_version_with_different_bytes_is_refused() {
        // Install v0.10.0 from a repo serving artifact A…
        let artifact_a = b"artifact-A".to_vec();
        let md5_a = ferrofin_common::extensions::md5_hex(&artifact_a);
        let state_dir = tempfile::tempdir().unwrap();
        let wasm_root = tempfile::tempdir().unwrap();
        let wasm_dir = wasm_root.path().join("plugins");
        let installer = |base_url: String| {
            let mgr = FerrofinPluginManager::new(Vec::new(), state_dir.path().to_path_buf())
                .with_installer(
                    wasm_dir.clone(),
                    Arc::new(StubValidator {
                        id: Ok(PKG_ID),
                        abi: TEST_ABI,
                    }),
                    Arc::new(FlagLifecycle(AtomicBool::new(false))),
                );
            (mgr, base_url)
        };
        {
            let (base, _stop) = repo_server(
                |base| manifest_json(base, &md5_a, None, TEST_ABI),
                artifact_a,
            );
            let (mgr, base) = installer(base);
            mgr.set_repositories(vec![RepositoryInfo {
                name: Some("test".to_owned()),
                url: Some(format!("{base}/manifest.json")),
                enabled: true,
            }])
            .await
            .unwrap();
            mgr.install_package("HelloPkg", None, None, None)
                .await
                .expect("first install");
        }
        // …then the repo swaps the bytes under the SAME version. A fresh
        // manager (state.json persisted the digest) must refuse — and a NEW
        // version with new bytes must still install.
        let artifact_b = b"artifact-B-tampered".to_vec();
        let md5_b = ferrofin_common::extensions::md5_hex(&artifact_b);
        let (base, _stop) = repo_server(
            |base| manifest_json(base, &md5_b, None, TEST_ABI),
            artifact_b,
        );
        let (mgr, base) = installer(base);
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("test".to_owned()),
            url: Some(format!("{base}/manifest.json")),
            enabled: true,
        }])
        .await
        .unwrap();
        let err = mgr
            .install_package("HelloPkg", None, Some("0.10.0"), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("immutable"), "{err}");
        // The 0.9.0 entry in the manifest was never installed before, so its
        // (new) bytes are fine — version pinning is per version, not global.
        mgr.install_package("HelloPkg", None, Some("0.9.0"), None)
            .await
            .expect("a never-installed version accepts new bytes");
    }

    #[tokio::test]
    async fn repository_cannot_squat_a_compiled_in_id_but_upgrades_pass() {
        // A manifest claiming a compiled-in extension's guid must be
        // refused (otherwise the restart registers two plugins with one id
        // and `find()` silently addresses the wrong one)…
        let artifact = b"bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let state_dir = tempfile::tempdir().unwrap();
        let wasm_root = tempfile::tempdir().unwrap();
        let wasm_dir = wasm_root.path().join("plugins");
        let (base, _stop) = repo_server(
            |base| manifest_json(base, &md5, None, TEST_ABI),
            artifact.clone(),
        );
        let mgr = FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(
                descriptor(PKG_ID, "Compiled-in", true),
                None,
            )],
            state_dir.path().to_path_buf(),
        )
        .with_installer(
            wasm_dir.clone(),
            Arc::new(StubValidator {
                id: Ok(PKG_ID),
                abi: TEST_ABI,
            }),
            Arc::new(FlagLifecycle(AtomicBool::new(false))),
        );
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("test".to_owned()),
            url: Some(format!("{base}/manifest.json")),
            enabled: true,
        }])
        .await
        .unwrap();
        let err = mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("compiled-in"), "{err}");

        // …but the same registry state WITH a staged artifact is a loaded
        // WASM plugin being upgraded — that must keep working.
        std::fs::create_dir_all(&wasm_dir).unwrap();
        std::fs::write(wasm_dir.join(format!("{PKG_ID}.wasm")), b"old").unwrap();
        mgr.install_package("HelloPkg", None, None, None)
            .await
            .expect("upgrade of an installed wasm plugin");
        assert_eq!(
            std::fs::read(wasm_dir.join(format!("{PKG_ID}.wasm"))).unwrap(),
            artifact,
            "upgrade replaced the staged artifact"
        );
    }

    #[tokio::test]
    async fn read_capped_enforces_the_streamed_limit() {
        // Body larger than the cap, served WITHOUT content-length — only
        // the running streamed count can catch it.
        let (base, _stop) = raw_server(|_| {
            Box::new(|_| {
                let mut out =
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n"
                        .to_vec();
                out.extend_from_slice(&[b'x'; 2048]);
                out
            })
        });
        let resp = reqwest::get(format!("{base}/big")).await.unwrap();
        let err = super::read_capped(resp, 1024, &base).await.unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
        // Under the cap passes through intact.
        let resp = reqwest::get(format!("{base}/big")).await.unwrap();
        let ok = super::read_capped(resp, 4096, &base).await.unwrap();
        assert_eq!(ok.len(), 2048);
    }

    /// `InstallationManager.PackageDownloadTimeout`: the artifact download has
    /// a total budget besides the idle timeouts, so a repository that trickles
    /// bytes cannot hold an install (or the Update Plugins task) open, and its
    /// expiry says the download timed out.
    #[tokio::test]
    async fn artifact_download_has_a_total_budget() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/plugin.wasm", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n")
                .await;
            // One byte every 20 ms: never idle long enough for the read timeout.
            for _ in 0..100 {
                if stream.write_all(b"x").await.is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let version = ferrofin_model::updates::VersionInfo {
            version: "1.0.0".to_owned(),
            checksum: Some("0".repeat(32)),
            ..Default::default()
        };
        let budget = std::time::Duration::from_millis(300);
        let err = super::download_and_verify(&url, "Slow", &version, true, 1 << 20, budget)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    /// `InstallationManager` asks for a manifest and a package through
    /// `NamedClient.Default`: the server's `User-Agent` and the `Accept` list.
    #[tokio::test]
    async fn repository_requests_have_the_default_client_headers() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&seen);
        let (base, _stop) = raw_server(move |_| {
            Box::new(move |request| {
                log.lock().unwrap().push(request.to_ascii_lowercase());
                http_ok("application/json", b"[]")
            })
        });
        let dir = tempfile::tempdir().unwrap();
        let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf());
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("headers".to_owned()),
            url: Some(format!("{base}/manifest.json")),
            enabled: true,
        }])
        .await
        .unwrap();
        mgr.list_packages().await.unwrap();
        let version = ferrofin_model::updates::VersionInfo {
            version: "1.0.0".to_owned(),
            checksum: Some("0".repeat(32)),
            ..Default::default()
        };
        // The body is no package: only the request matters here.
        let budget = std::time::Duration::from_secs(5);
        let _ = super::download_and_verify(
            &format!("{base}/plugin.wasm"),
            "Headers",
            &version,
            true,
            1 << 20,
            budget,
        )
        .await;

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        let agent = format!(
            "\r\nuser-agent: {}\r\n",
            ferrofin_health::USER_AGENT.to_ascii_lowercase()
        );
        for request in seen.iter() {
            assert!(request.contains(&agent), "{request}");
            assert!(
                request.contains(
                    "\r\naccept: application/json; q=1.0, application/xml; q=0.9, */*; q=0.8\r\n"
                ),
                "{request}"
            );
        }
    }

    /// A repository answering anything but a success, a redirect the client
    /// did not follow included, lists nothing whatever its body holds:
    /// `GetFromJsonAsync` throws the `HttpRequestException` that
    /// `GetPackages` answers with no packages. The warning names the
    /// repository and only the scheme and host of its URL.
    #[tokio::test]
    async fn a_manifest_with_a_failure_status_lists_nothing() {
        let logs = crate::test_support::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        for status in ["500 Internal Server Error", "404 Not Found", "302 Found"] {
            let (base, _stop) = raw_server(move |base| {
                let manifest = manifest_json(base, &"0".repeat(32), None, TEST_ABI);
                Box::new(move |_| {
                    let mut out = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        manifest.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(manifest.as_bytes());
                    out
                })
            });
            let dir = tempfile::tempdir().unwrap();
            let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf());
            mgr.set_repositories(vec![RepositoryInfo {
                name: Some("failing".to_owned()),
                url: Some(format!(
                    "{base}/path-secret/manifest.json?token=query-secret"
                )),
                enabled: true,
            }])
            .await
            .unwrap();
            let packages = mgr
                .list_packages()
                .await
                .expect("the catalog still answers");
            assert!(packages.is_empty(), "{status}: {packages:?}");
        }
        // A transport failure: nothing listens there any more.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        let dir = tempfile::tempdir().unwrap();
        let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf());
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("unreachable".to_owned()),
            url: Some(format!(
                "http://{addr}/path-secret/manifest.json?token=query-secret"
            )),
            enabled: true,
        }])
        .await
        .unwrap();
        let packages = mgr.list_packages().await.unwrap();
        assert!(packages.is_empty(), "{packages:?}");

        let text = logs.text();
        let count = |message| text.matches(message).count();
        assert_eq!(
            count("plugin repository manifest request failed"),
            3,
            "{text}"
        );
        assert_eq!(
            count("failed to fetch plugin repository manifest"),
            1,
            "{text}"
        );
        assert!(text.contains("repository=failing"), "{text}");
        assert!(text.contains("repository=unreachable"), "{text}");
        assert!(text.contains("url=http://127.0.0.1:"), "{text}");
        for secret in ["path-secret", "query-secret"] {
            assert!(!text.contains(secret), "{secret} logged: {text}");
        }
    }

    #[tokio::test]
    async fn oversized_manifest_is_skipped_not_fatal() {
        // A repository serving a manifest over MAX_MANIFEST_BYTES is skipped
        // with a warning; the catalog call itself still succeeds.
        let big = usize::try_from(super::MAX_MANIFEST_BYTES).unwrap() + 1;
        let (base, _stop) = raw_server(move |_| {
            Box::new(move |_| {
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {big}\r\nconnection: close\r\n\r\n"
                )
                .into_bytes();
                out.extend_from_slice(&vec![b'['; big]);
                out
            })
        });
        let dir = tempfile::tempdir().unwrap();
        let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf());
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("huge".to_owned()),
            url: Some(format!("{base}/manifest.json")),
            enabled: true,
        }])
        .await
        .unwrap();
        let packages = mgr.list_packages().await.expect("catalog still succeeds");
        assert!(
            packages.is_empty(),
            "oversized manifest contributed nothing"
        );
    }

    #[tokio::test]
    async fn list_packages_stamps_repository_provenance() {
        // The manifest lies about its own provenance; the stamped values
        // must come from the repository actually fetched.
        let artifact = b"bytes".to_vec();
        let md5 = ferrofin_common::extensions::md5_hex(&artifact);
        let (base, _stop) = repo_server(
            |base| {
                manifest_json(base, &md5, None, TEST_ABI)
                    .replace("\"repositoryName\":\"test\"", "\"repositoryName\":\"liar\"")
                    .replace(
                        &format!("\"repositoryUrl\":\"{base}/manifest.json\""),
                        "\"repositoryUrl\":\"https://evil.example\"",
                    )
            },
            artifact,
        );
        let dir = tempfile::tempdir().unwrap();
        let mgr = FerrofinPluginManager::new(Vec::new(), dir.path().to_path_buf());
        let repo_url = format!("{base}/manifest.json");
        mgr.set_repositories(vec![RepositoryInfo {
            name: Some("honest".to_owned()),
            url: Some(repo_url.clone()),
            enabled: true,
        }])
        .await
        .unwrap();
        let packages = mgr.list_packages().await.unwrap();
        let pkg = packages.iter().find(|p| p.id == PKG_ID).unwrap();
        for v in &pkg.versions {
            assert_eq!(v.repository_name, "honest");
            assert_eq!(v.repository_url, repo_url);
        }
    }
}
