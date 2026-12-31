//! The Tier-1b **WASM plugin host** — runtime-installable, sandboxed plugins
//! for Ferrofin (see `docs/EXTENSIONS.md`).
//!
//! Users drop `ferrofin:plugin`-world components into `{data_dir}/plugins/`;
//! at startup [`WasmPluginHost::load`] compiles and instantiates each one,
//! and the composition root surfaces them through the **same seams as
//! compiled-in extensions**: [`RegisteredPlugin`] entries for the
//! `/Plugins` API and [`ScheduledTask`] registrations for the dashboard —
//! to `ferrofin-api` a WASM plugin is indistinguishable from a Tier-1a one.
//!
//! # Security model
//! Guests get **no filesystem and no direct network**: the world imports one
//! host interface, `host` in `wit/ferrofin-plugin.wit`, and the WASI context
//! a std guest links against grants nothing (no preopens, sockets or
//! environment). That file is the entire attack surface and the one list of
//! what a plugin may do, from logging and host-mediated `http-fetch` to the
//! library writes and media extraction, each with its scope. Every guest call
//! runs under an epoch deadline (`FERROFIN_WASM_CALL_TIMEOUT_SECS`) and a
//! linear-memory cap (`FERROFIN_WASM_MEMORY_LIMIT_MB`); a trap, overrun, or
//! cap hit fails that call only, and repeated failures trip a breaker that
//! deadlines the plugin until restart ([`runtime::BREAKER_LIMIT`]). The
//! server never goes down with a plugin.

pub mod access;
pub mod bindings;
pub mod capabilities;
pub mod contract;
mod item_links;
mod media_sources;
mod page_access;
mod people;
pub mod runtime;
mod surroundings;
mod watch_state;

pub use contract::{PLUGIN_ABI, SUPPORTED_ABIS};

/// The hand-written canonical-ABI component implementing the [`PLUGIN_ABI`]
/// world, as WAT text — the shared test fixture for
/// this crate's host tests and the server-level HTTP test (compiled at test
/// time via the `wat` crate; no `.wasm` binaries in the repo). Not a public
/// API: test support only.
#[doc(hidden)]
pub const TEST_FIXTURE_WAT: &str = include_str!("test_fixture.wat");

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use tracing::field::display;
use tracing::{debug, error, info, warn};
use uuid::Uuid;
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Config as WasmConfig, Engine};

use ferrofin_model::entities::ImageType;
use ferrofin_model::extensions::order_by_language_descending;
use ferrofin_providers::destination::PrivateAllowList;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::{
    AUTHENTICATION_FAILED, EventSubscriber, ITEMS_CHANGED, PENDING_RESTART, PLUGIN_INSTALLED,
    PLUGIN_UNINSTALLED, PLUGIN_UPDATED, USER_CREATED, USER_DELETED, USER_LOCKED_OUT,
    USER_PASSWORD_CHANGED, consumer_done,
};
use ferrofin_traits::page_rules::PageRules;
use ferrofin_traits::plugins::{
    PluginConfigPage, PluginDescriptor, PluginManager, PluginOfferedItemStore, RegisteredPlugin,
};
use ferrofin_traits::tasks::{ScanCancel, ScheduledTask, TaskProgress};

use crate::bindings::HostState;
use crate::bindings::types::PageAccess;
use crate::contract::{Guest, GuestPre, Refused, abi_version, unsupported_reason};
use crate::runtime::{EPOCH_TICK, InstanceSpec, RuntimeHandle};

/// The domain events forwarded to every enabled plugin's `on-event` export,
/// whatever contract it was built for. A new event goes to [`NEWER_EVENTS`].
pub const FORWARDED_EVENTS: [&str; 10] = [
    "LibraryChanged",
    "RefreshProgress",
    "PlaybackStart",
    "PlaybackProgress",
    "PlaybackStopped",
    "SessionStarted",
    "SessionEnded",
    "AuthenticationSucceeded",
    "UserUpdated",
    "TaskCompleted",
];

/// The events a plugin built for 0.6.0 or later receives as well. An older
/// one goes on receiving what it was built for.
pub const NEWER_EVENTS: [&str; 9] = [
    USER_CREATED,
    USER_DELETED,
    USER_PASSWORD_CHANGED,
    USER_LOCKED_OUT,
    AUTHENTICATION_FAILED,
    PLUGIN_INSTALLED,
    PLUGIN_UPDATED,
    PLUGIN_UNINSTALLED,
    PENDING_RESTART,
];

/// The event for a saved play state, favorite or like, also for plugins built
/// for 0.6.0 or later. It never crosses the bus: it is built only while a
/// plugin that may have it is enabled ([`WasmPluginHost::watch_state_listener`]).
pub const USER_DATA_SAVED: &str = "UserDataSaved";

/// The bus event a [`FORWARDED_EVENTS`] name is delivered from. A plugin's
/// `LibraryChanged` is every batch of library changes, unfiltered — the
/// notifier's in-process [`ITEMS_CHANGED`]
/// — since the client push goes to each user's sessions and never through
/// the bus. The other names are published on the bus as they are.
fn bus_event(event_name: &'static str) -> &'static str {
    match event_name {
        "LibraryChanged" => ITEMS_CHANGED,
        other => other,
    }
}

/// Resolved host settings, with the plan's defaults applied.
///
/// All three are `FERROFIN_*` bootstrap knobs (settings-over-constants,
/// decided 2026-08-06/07); `None`s from the config layer land on the
/// defaults here.
#[derive(Debug, Clone)]
pub struct WasmSettings {
    /// Per-guest-call deadline in seconds (`FERROFIN_WASM_CALL_TIMEOUT_SECS`,
    /// default 30 — confirmed 2026-08-07).
    pub call_timeout_secs: u32,
    /// How long past a call's deadline its caller waits before the call is
    /// lost and the plugin disabled until restart, in seconds
    /// (`FERROFIN_WASM_CALL_GRACE_SECS`, default 10 — owner decision on
    /// gl-600, 2026-10-31). More than one epoch tick, so a guest within its
    /// budget is never declared lost.
    pub call_grace_secs: u32,
    /// Per-plugin linear-memory cap in MiB (`FERROFIN_WASM_MEMORY_LIMIT_MB`,
    /// default 128 — confirmed 2026-08-13 after the measured ~6–7 MiB
    /// marginal RSS per plugin; a `memory.grow` ceiling, never a reservation).
    pub memory_limit_mb: u32,
    /// Per-plugin event queue depth (`FERROFIN_WASM_EVENT_QUEUE_CAPACITY`,
    /// default 256 — inherits the approved bus-capacity setting). Web
    /// requests may hold at most half of it
    /// ([`runtime::web_request_slots`]), those without a sign-in half of that
    /// ([`runtime::anonymous_request_slots`]).
    pub event_queue_capacity: u32,
    /// Per-plugin total KV-state cap in MiB
    /// (`FERROFIN_WASM_STATE_LIMIT_MB`, default 8 — settings/cursors fit
    /// easily; stats-heavy plugins may need more).
    pub state_limit_mb: u32,
    /// Cap on one downloaded remote-artwork candidate, in MiB
    /// (`FERROFIN_WASM_IMAGE_DOWNLOAD_MB`, default 20 — posters/backdrops
    /// are single-digit MiB; anything larger is not artwork).
    pub image_download_mb: u32,
    /// Wall-clock bound for one artwork download, in seconds
    /// (`FERROFIN_WASM_IMAGE_TIMEOUT_SECS`, default 30 — a CDN GET, not a
    /// transfer job).
    pub image_timeout_secs: u32,
    /// Cap on one `write-lyrics`/`write-subtitles` payload, in MiB
    /// (`FERROFIN_WASM_WRITE_CONTENT_MB`, default 2 — settings-class
    /// writes, not media).
    pub write_content_mb: u32,
    /// Cap on one extracted subtitle track, in MiB
    /// (`FERROFIN_WASM_SUBTITLE_EXTRACT_MB`, default 10 — generous for SRT
    /// text).
    pub subtitle_extract_mb: u32,
    /// The private/loopback HTTP destinations plugins may reach
    /// (`FERROFIN_WASM_PRIVATE_HTTP_ALLOW`, comma-separated): `<plugin
    /// id>=<host, address or network>` for one destination of one plugin, a
    /// plugin id alone for all of them, or `*` for all of them and every
    /// plugin. Default empty: private destinations denied.
    /// KNOWN UX DEBT: UUIDs are hard to audit later — accepting plugin
    /// names here too is a planned improvement.
    pub private_http_allow: Vec<String>,
    /// Ids of the compiled-in plugins (not a knob: the composition root
    /// fills it). A file declaring one is never loaded — otherwise it would
    /// run every surface it declares, gated on and fed the compiled-in
    /// plugin's flag and configuration, while invisible on `/Plugins`.
    pub reserved_ids: Vec<Uuid>,
    /// Files an uninstall marked for deletion that the start could not
    /// delete (not a knob: the composition root fills it). None is loaded,
    /// as upstream skips a plugin whose status is `Deleted`.
    pub skipped_files: Vec<std::path::PathBuf>,
}

impl Default for WasmSettings {
    fn default() -> Self {
        Self {
            call_timeout_secs: 30,
            call_grace_secs: 10,
            memory_limit_mb: 128,
            event_queue_capacity: 256,
            state_limit_mb: 8,
            image_download_mb: 20,
            image_timeout_secs: 30,
            write_content_mb: 2,
            subtitle_extract_mb: 10,
            private_http_allow: Vec::new(),
            reserved_ids: Vec::new(),
            skipped_files: Vec::new(),
        }
    }
}

impl WasmSettings {
    /// Reserves the compiled-in plugins' ids (see
    /// [`reserved_ids`](Self::reserved_ids)).
    #[must_use]
    pub fn with_reserved_ids(mut self, ids: impl IntoIterator<Item = Uuid>) -> Self {
        self.reserved_ids = ids.into_iter().collect();
        self
    }

    /// Never loads `files` (see [`skipped_files`](Self::skipped_files)).
    #[must_use]
    pub fn with_skipped_files(mut self, files: Vec<std::path::PathBuf>) -> Self {
        self.skipped_files = files;
        self
    }

    /// Overrides the grace past a call's deadline
    /// (`FERROFIN_WASM_CALL_GRACE_SECS`; `None`/zero keeps the default).
    #[must_use]
    pub fn with_call_grace_secs(mut self, secs: Option<u32>) -> Self {
        if let Some(secs) = secs.filter(|&v| v > 0) {
            self.call_grace_secs = secs;
        }
        self
    }

    /// A fresh watch for one plugin's guest calls under these settings.
    fn call_watch(&self) -> Arc<runtime::CallWatch> {
        Arc::new(runtime::CallWatch::new(
            std::time::Duration::from_secs(u64::from(self.call_timeout_secs)),
            std::time::Duration::from_secs(u64::from(self.call_grace_secs)),
        ))
    }

    /// Overrides the per-plugin total state cap
    /// (`FERROFIN_WASM_STATE_LIMIT_MB`; `None`/zero keeps the default).
    #[must_use]
    pub fn with_state_limit_mb(mut self, mb: Option<u32>) -> Self {
        if let Some(mb) = mb.filter(|&v| v > 0) {
            self.state_limit_mb = mb;
        }
        self
    }

    /// Overrides the artwork-download size cap
    /// (`FERROFIN_WASM_IMAGE_DOWNLOAD_MB`; `None`/zero keeps the default).
    #[must_use]
    pub fn with_image_download_mb(mut self, mb: Option<u32>) -> Self {
        if let Some(mb) = mb.filter(|&v| v > 0) {
            self.image_download_mb = mb;
        }
        self
    }

    /// Overrides the artwork-download timeout
    /// (`FERROFIN_WASM_IMAGE_TIMEOUT_SECS`; `None`/zero keeps the default).
    #[must_use]
    pub fn with_image_timeout_secs(mut self, secs: Option<u32>) -> Self {
        if let Some(secs) = secs.filter(|&v| v > 0) {
            self.image_timeout_secs = secs;
        }
        self
    }

    /// Overrides the lyric/subtitle write cap
    /// (`FERROFIN_WASM_WRITE_CONTENT_MB`; `None`/zero keeps the default).
    #[must_use]
    pub fn with_write_content_mb(mut self, mb: Option<u32>) -> Self {
        if let Some(mb) = mb.filter(|&v| v > 0) {
            self.write_content_mb = mb;
        }
        self
    }

    /// Overrides the extracted-subtitle-track cap
    /// (`FERROFIN_WASM_SUBTITLE_EXTRACT_MB`; `None`/zero keeps the default).
    #[must_use]
    pub fn with_subtitle_extract_mb(mut self, mb: Option<u32>) -> Self {
        if let Some(mb) = mb.filter(|&v| v > 0) {
            self.subtitle_extract_mb = mb;
        }
        self
    }

    /// Whether the allowlist lets plugin `id` reach every destination, private
    /// or not: it holds the id alone, or `*`.
    #[must_use]
    pub fn allows_private_http(&self, id: Uuid) -> bool {
        self.private_http_allow.iter().any(|entry| {
            let entry = entry.trim();
            entry == "*" || Uuid::parse_str(entry).is_ok_and(|u| u == id)
        })
    }

    /// The private destinations the allowlist names for plugin `id`.
    #[must_use]
    pub fn private_destinations(&self, id: Uuid) -> PrivateAllowList {
        let named: Vec<&str> = self
            .private_http_allow
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .filter(|(plugin, _)| Uuid::parse_str(plugin.trim()).is_ok_and(|u| u == id))
            .map(|(_, destination)| destination)
            .collect();
        PrivateAllowList::parse(&named.join(",")).0
    }
}

/// The entries of `raw` (`FERROFIN_WASM_PRIVATE_HTTP_ALLOW`) that allow
/// nothing because they are malformed, each with the reason, for the
/// configuration to warn about.
#[must_use]
pub fn refused_private_http_entries(raw: &str) -> Vec<(String, &'static str)> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && *entry != "*")
        .filter_map(|entry| {
            let (plugin, destination) = match entry.split_once('=') {
                Some((plugin, destination)) => (plugin.trim(), Some(destination.trim())),
                None => (entry, None),
            };
            let reason = if Uuid::parse_str(plugin).is_err() {
                "does not start with a plugin id (write <plugin id>=<destination> for each \
                 destination)"
            } else {
                match destination {
                    None => return None,
                    Some("") => "names no destination after the `=`",
                    Some("*") => "names every destination; write the plugin id alone for that",
                    Some(destination) => PrivateAllowList::parse(destination).1.pop()?.1,
                }
            };
            Some((entry.to_owned(), reason))
        })
        .collect()
}

impl WasmSettings {
    /// Overlays the optional bootstrap-config values onto the defaults,
    /// ignoring zeros (a zero limit would make every call/allocation fail —
    /// treat it as "unset", matching `FERROFIN_METRICS_SAMPLE_INTERVAL`).
    #[must_use]
    pub fn resolve(
        call_timeout_secs: Option<u32>,
        memory_limit_mb: Option<u32>,
        event_queue_capacity: Option<u32>,
        private_http_allow: Option<&str>,
    ) -> Self {
        let d = Self::default();
        Self {
            call_timeout_secs: call_timeout_secs
                .filter(|&v| v > 0)
                .unwrap_or(d.call_timeout_secs),
            memory_limit_mb: memory_limit_mb
                .filter(|&v| v > 0)
                .unwrap_or(d.memory_limit_mb),
            event_queue_capacity: event_queue_capacity
                .filter(|&v| v > 0)
                .unwrap_or(d.event_queue_capacity),
            private_http_allow: private_http_allow.map_or_default(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(str::to_owned)
                    .collect()
            }),
            // The remaining caps resolve through their `with_*` builders.
            ..d
        }
    }
}

/// One successfully loaded plugin: its identity, seed config, advertised
/// tasks, and the handle into its runtime thread.
pub struct LoadedPlugin {
    /// The `/Plugins` descriptor built from the guest's `descriptor` export.
    pub descriptor: PluginDescriptor,
    /// The contract version the plugin was built for, one of
    /// [`SUPPORTED_ABIS`].
    pub abi: &'static str,
    /// The guest's `default-config` JSON (validated as JSON at load).
    pub default_config: Vec<u8>,
    /// The guest's advertised tasks.
    pub tasks: Vec<bindings::types::TaskDescriptor>,
    /// The guest's authored dashboard settings pages (may be empty — the
    /// host synthesizes a generic JSON editor in that case; see
    /// `fallback_config_page`).
    pub config_pages: Vec<bindings::types::ConfigPage>,
    /// The guest's declared web-file transformations (applied by the host
    /// while the plugin is enabled; see the WIT trust note).
    pub web_transforms: Vec<bindings::types::WebTransform>,
    /// The item kinds this plugin analyzes (empty = not an analyzer).
    pub scan_targets: Vec<String>,
    /// The plugin's named-provider identity, when it is one.
    pub provider_info: Option<bindings::types::ProviderDescriptor>,
    /// The image types it can supply for the kinds of its provider identity.
    image_types: Vec<ImageType>,
    /// Whether it answers the Identify dialog (the `identify` world).
    searches: bool,
    /// Which optional sources it is.
    sources: contract::Sources,
    /// The `.wasm` file the plugin was loaded from, under whatever name it was
    /// dropped in as; uninstalling the plugin deletes it.
    pub artifact: std::path::PathBuf,
    /// Where the plugin's KV state persists. The analysis pass's host-reserved
    /// keys sit there too: the watermark it kept before recording each offer,
    /// which it reads once to switch over.
    state_path: std::path::PathBuf,
    /// The plugin's parsed declared-egress policy — the artwork-download
    /// path re-checks it host-side (the guest only names URLs).
    egress: Arc<capabilities::EgressPolicy>,
    /// The kinds of access the plugin has (see [`access::Group`]).
    pub access: access::Groups,
    /// Who may open which of the plugin's own pages.
    page_rules: page_access::PageRules,
    /// Whether the admin granted this plugin all of the private network (the
    /// grant supersedes declared egress, exactly as in `http-fetch`).
    private_http_allowed: bool,
    /// The HTTP clients this plugin fetches with, for host-side downloads made
    /// on its behalf (artwork) too.
    http: Arc<capabilities::GuestHttp>,
    runtime: RuntimeHandle,
    /// Short-lived snapshot of the enabled flag and configuration for the
    /// event fan-out. Events fire often (`PlaybackProgress` per session per
    /// tick); without this each one would spawn a task and read the plugin
    /// manager just to decide whether to deliver. The TTL only delays a
    /// dashboard change taking effect on event delivery — never correctness
    /// (events are droppable hints). The configuration is shared, not copied,
    /// by every event delivered in the window.
    event_cache: std::sync::Mutex<Option<(std::time::Instant, bool, Arc<str>)>>,
}

/// How long the event fan-out trusts a cached snapshot before refreshing
/// — the same seconds-scale window as the metadata gate cache. A saved
/// configuration reaches `on-event` within this window plus the time the
/// event waits in the plugin's queue (the snapshot is taken when it is queued).
const EVENT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

impl LoadedPlugin {
    /// Whether the plugin has the access group behind `name`, a host function,
    /// an export or a forwarded event, or `name` needs none.
    fn may_use(&self, name: &str) -> bool {
        access::Group::behind(name).is_none_or(|group| self.access.contains(&group))
    }

    /// Whether the event `name` goes to the plugin.
    fn receives(&self, name: &str) -> bool {
        self.may_use(name) && (FORWARDED_EVENTS.contains(&name) || self.abi != contract::ABI_0_5)
    }

    /// Whether the plugin is enabled, and its configuration, read again once
    /// they are older than [`EVENT_CACHE_TTL`].
    async fn event_state(&self, plugin_manager: &dyn PluginManager) -> (bool, Arc<str>) {
        if let Some(state) = self.cached_event_state() {
            return state;
        }
        let id = self.descriptor.id;
        let enabled = matches!(
            plugin_manager.get_plugin(id).await,
            Ok(Some(descriptor)) if descriptor.enabled
        );
        let config: Arc<str> = if enabled {
            plugin_manager
                .get_plugin_configuration(id)
                .await
                .map_or_else(
                    |_| Arc::from("{}"),
                    |bytes| String::from_utf8_lossy(&bytes).into(),
                )
        } else {
            Arc::from("{}")
        };
        self.store_event_state(enabled, Arc::clone(&config));
        (enabled, config)
    }

    /// Drives `run-task` directly with an empty config snapshot, bypassing
    /// the enabled-flag gate — a test seam for exercising containment paths
    /// (traps, deadlines, the limiter, the breaker) that the fixture exposes
    /// as task ids. Not for production call sites: real runs go through the
    /// [`ScheduledTask`] adapter.
    #[doc(hidden)]
    pub async fn run_task_for_test(&self, task_id: String) -> Result<(), String> {
        self.runtime.run_task(task_id, String::from("{}")).await
    }

    /// Drives `handle-request` directly with an empty config — the same
    /// test seam as [`run_task_for_test`], for exercising the request
    /// path's containment (traps, the breaker) without the HTTP layer.
    ///
    /// [`run_task_for_test`]: Self::run_task_for_test
    #[doc(hidden)]
    pub async fn handle_request_for_test(
        &self,
        request: bindings::types::PluginRequest,
    ) -> Result<bindings::types::PluginResponse, String> {
        self.runtime
            .handle_request(request, String::from("{}"))
            .await
            .map_err(|err| err.to_string())
    }

    /// The cached enabled flag and configuration if still fresh, else `None`
    /// (caller must refresh from the plugin manager).
    fn cached_event_state(&self) -> Option<(bool, Arc<str>)> {
        self.event_cache
            .lock()
            .expect("event cache lock poisoned")
            .as_ref()
            .filter(|(at, _, _)| at.elapsed() < EVENT_CACHE_TTL)
            .map(|(_, enabled, config)| (*enabled, Arc::clone(config)))
    }

    /// Records a freshly-read enabled flag and configuration.
    fn store_event_state(&self, enabled: bool, config: Arc<str>) {
        *self.event_cache.lock().expect("event cache lock poisoned") =
            Some((std::time::Instant::now(), enabled, config));
    }
}

/// The loaded plugin set plus the shared engine machinery.
pub struct WasmPluginHost {
    plugins: Vec<Arc<LoadedPlugin>>,
    /// The files built for a contract version this build does not speak:
    /// listed, never started.
    unsupported: Vec<RegisteredPlugin>,
    /// One cell shared by every plugin's `HostState` (and every rebuild):
    /// filling it arms `query-items`/`write-media-segments` host functions.
    collaborators: Arc<std::sync::OnceLock<capabilities::Collaborators>>,
    /// The resolved host settings — kept for host-side work done outside a
    /// guest store (the artwork download cap/timeout).
    settings: WasmSettings,
}

impl WasmPluginHost {
    /// Scans `plugins_dir` for `*.wasm` components and loads each one.
    ///
    /// **Blocking** (compilation is CPU-heavy) — call via `spawn_blocking`
    /// from async contexts. A missing directory is an empty host, not an
    /// error. A component that fails to compile, does not match the contract
    /// it names, reports an invalid descriptor, or duplicates an id is
    /// **skipped with an `error!`** — one bad file never blocks the server
    /// or the other plugins. One built for a contract version not in
    /// [`SUPPORTED_ABIS`] is listed as not supported and never started. With
    /// no `*.wasm` file it builds nothing: no engine, no epoch-ticker thread,
    /// no guest HTTP clients. A file in [`WasmSettings::skipped_files`] is not
    /// loaded at all.
    ///
    /// It also removes the segment cache (`{id}.segments/`) of every plugin
    /// not installed, unless the directory could not be listed or a file
    /// failed to load before its id was read.
    ///
    /// # Errors
    /// Only on engine construction failure (a wasmtime misconfiguration —
    /// effectively a bug, but the caller decides whether to boot without
    /// WASM support rather than us panicking).
    ///
    /// # Panics
    /// Only if the OS refuses to spawn the epoch-ticker thread (startup-time
    /// resource exhaustion — the process is already unviable).
    // One pass over the directory: list, load and refuse per file, then sweep.
    #[allow(clippy::too_many_lines)]
    pub fn load(plugins_dir: &Path, settings: &WasmSettings) -> Result<Self, ServiceError> {
        // Whether every plugin file's id is known: only then can a segment
        // cache be told to belong to no plugin.
        let mut all_ids_read = true;
        let mut paths: Vec<_> = match std::fs::read_dir(plugins_dir) {
            Ok(entries) => entries
                .filter_map(|entry| {
                    all_ids_read &= entry.is_ok();
                    entry.ok()
                })
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "wasm"))
                .filter(|p| !settings.skipped_files.contains(p))
                .collect(),
            // A missing directory is the normal no-plugins state; anything
            // else (permissions, I/O) must not masquerade as it.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                warn!(
                    dir = %plugins_dir.display(),
                    %err,
                    "cannot read the wasm plugins directory; continuing without plugins"
                );
                all_ids_read = false;
                Vec::new()
            }
        };
        paths.sort();
        if paths.is_empty() {
            if all_ids_read {
                remove_orphaned_segment_caches(plugins_dir, &[]);
            }
            return Ok(Self {
                settings: settings.clone(),
                ..Self::empty()
            });
        }

        let (engine, linker) = build_runtime_parts(settings)?;
        // load() runs on a blocking thread (spawn_blocking at the composition
        // root), so eager client construction is safe here.
        let http = build_guest_http_client(settings, PrivateAllowList::default())?;
        let collaborators: Arc<std::sync::OnceLock<capabilities::Collaborators>> =
            Arc::new(std::sync::OnceLock::new());

        let mut plugins: Vec<Arc<LoadedPlugin>> = Vec::new();
        let mut unsupported: Vec<RegisteredPlugin> = Vec::new();
        // Every file's id, the refused ones' too: their caches stay.
        let mut ids: Vec<Uuid> = Vec::new();
        for path in paths {
            let mut loaded =
                match load_one_guarded(&engine, &linker, &path, settings, &http, &collaborators) {
                    LoadOutcome::Loaded(loaded) => *loaded,
                    LoadOutcome::Unsupported(abi) => {
                        unsupported.push(unsupported_plugin(&path, &abi));
                        all_ids_read = false;
                        continue;
                    }
                    LoadOutcome::Skipped => {
                        all_ids_read = false;
                        continue;
                    }
                };
            ids.push(loaded.descriptor.id);
            if settings.reserved_ids.contains(&loaded.descriptor.id) {
                error!(
                    path = %path.display(),
                    plugin_id = %loaded.descriptor.id,
                    "wasm plugin id belongs to a compiled-in plugin; skipping this file"
                );
                continue;
            }
            if plugins
                .iter()
                .any(|p| p.descriptor.id == loaded.descriptor.id)
            {
                error!(
                    path = %path.display(),
                    plugin_id = %loaded.descriptor.id,
                    "duplicate wasm plugin id; skipping this file"
                );
                continue;
            }
            // A declared provider name is what the dashboard lists and what
            // the per-library gate matches on (case-insensitively) — a
            // collision with a built-in fetcher or another plugin would ride
            // that fetcher's checkbox/order and be impossible to toggle
            // apart. Normalized (trimmed) BEFORE the checks: HTML collapses
            // padding, so " TheMovieDb" would render identically to the real
            // entry.
            if let Some(info) = loaded.provider_info.as_mut() {
                if info.name.trim().len() != info.name.len() {
                    info.name = info.name.trim().to_owned();
                }
                let taken = plugins.iter().any(|p| {
                    p.provider_info
                        .as_ref()
                        .is_some_and(|i| provider_key(&i.name) == provider_key(&info.name))
                });
                let violation = provider_name_violation(&info.name)
                    .or_else(|| taken.then(|| "is already taken".to_owned()));
                if let Some(why) = violation {
                    error!(
                        path = %path.display(),
                        provider = info.name,
                        why,
                        "wasm plugin declares an unacceptable provider name; \
                         skipping this file"
                    );
                    continue;
                }
            }
            info!(
                plugin = loaded.descriptor.name,
                plugin_id = %loaded.descriptor.id,
                version = loaded.descriptor.version,
                abi = loaded.abi,
                access = ?loaded.access,
                tasks = loaded.tasks.len(),
                path = %path.display(),
                "loaded wasm plugin"
            );
            plugins.push(Arc::new(loaded));
        }
        if all_ids_read {
            remove_orphaned_segment_caches(plugins_dir, &ids);
        }

        Ok(Self {
            plugins,
            unsupported,
            collaborators,
            settings: settings.clone(),
        })
    }

    /// A host with no plugins (no directory scanned, no engine started).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            plugins: Vec::new(),
            unsupported: Vec::new(),
            collaborators: Arc::new(std::sync::OnceLock::new()),
            settings: WasmSettings::default(),
        }
    }

    /// Builds the [`DynamicMetadataProvider`] adapters for every loaded
    /// plugin, in load order — remote metadata providers the scanner folds
    /// with the built-in ones at their configured rank (`metadata-lookup`
    /// in the world). Each adapter self-gates on the plugin's enabled flag via
    /// the collaborators cell, so it is inert until
    /// [`set_runtime_collaborators`](Self::set_runtime_collaborators) and
    /// while the plugin is disabled.
    ///
    /// [`DynamicMetadataProvider`]: ferrofin_traits::providers::DynamicMetadataProvider
    #[must_use]
    pub fn metadata_providers(
        &self,
    ) -> Vec<Arc<dyn ferrofin_traits::providers::DynamicMetadataProvider>> {
        self.plugins
            .iter()
            // The library options are the administrator's say over a named
            // provider; any other is handed every item, which needs its group.
            .filter(|plugin| plugin.provider_info.is_some() || plugin.may_use("metadata-lookup"))
            .map(|plugin| {
                Arc::new(self.provider(plugin))
                    as Arc<dyn ferrofin_traits::providers::DynamicMetadataProvider>
            })
            .collect()
    }

    /// The plugins that answer the Identify dialog, as search providers. Inert
    /// under the same conditions as [`metadata_providers`](Self::metadata_providers).
    #[must_use]
    pub fn remote_search_providers(
        &self,
    ) -> Vec<Arc<dyn ferrofin_providers::RemoteSearchProvider>> {
        self.plugins
            .iter()
            .filter(|plugin| plugin.searches)
            .map(|plugin| {
                Arc::new(self.provider(plugin)) as Arc<dyn ferrofin_providers::RemoteSearchProvider>
            })
            .collect()
    }

    /// The plugins that find subtitles, as the subtitle manager's providers.
    /// Inert under the same conditions as
    /// [`metadata_providers`](Self::metadata_providers), as the next two are.
    #[must_use]
    pub fn subtitle_providers(&self) -> Vec<Arc<dyn ferrofin_traits::subtitles::SubtitleProvider>> {
        self.sources(|sources| sources.subtitles)
            .map(|source| Arc::new(source) as Arc<_>)
            .collect()
    }

    /// The plugins that find lyrics, as the lyrics manager's providers.
    #[must_use]
    pub fn lyric_providers(&self) -> Vec<Arc<dyn ferrofin_traits::stubs::LyricProvider>> {
        self.sources(|sources| sources.lyrics)
            .map(|source| Arc::new(source) as Arc<_>)
            .collect()
    }

    /// The plugins that name similar titles, as the similar-items manager's
    /// providers.
    #[must_use]
    pub fn similar_providers(
        &self,
    ) -> Vec<Arc<dyn ferrofin_traits::library::RemoteSimilarItemsProvider>> {
        self.sources(|sources| sources.similar)
            .map(|source| Arc::new(media_sources::SimilarSource::new(source)) as Arc<_>)
            .collect()
    }

    /// The plugins that are the source `offers` tells, under the name of their
    /// `provider-info`: one without it is listed nowhere, so it is none.
    fn sources(
        &self,
        offers: fn(&contract::Sources) -> bool,
    ) -> impl Iterator<Item = WasmMetadataProvider> {
        self.plugins
            .iter()
            .filter(move |plugin| plugin.provider_info.is_some() && offers(&plugin.sources))
            .map(|plugin| self.provider(plugin))
    }

    fn provider(&self, plugin: &Arc<LoadedPlugin>) -> WasmMetadataProvider {
        WasmMetadataProvider {
            plugin: Arc::clone(plugin),
            collaborators: Arc::clone(&self.collaborators),
            gate_cache: std::sync::Mutex::new(None),
            dropped: std::sync::Mutex::default(),
            image_download_cap: self.settings.image_download_mb as usize * 1024 * 1024,
            image_download_timeout: std::time::Duration::from_secs(u64::from(
                self.settings.image_timeout_secs,
            )),
            content_cap: self.settings.write_content_mb as usize * 1024 * 1024,
        }
    }

    /// Actual loaded producers proven by their own persisted output/identity.
    /// Analysis targets alone do not declare a media-segment role.
    #[must_use]
    pub fn media_segment_providers(
        &self,
        plugins: &Arc<dyn PluginManager>,
    ) -> Vec<Arc<dyn ferrofin_traits::media_segments::MediaSegmentProvider>> {
        self.plugins
            .iter()
            .filter(|plugin| {
                let cache = plugin
                    .state_path
                    .with_file_name(format!("{}.segments", plugin.descriptor.id));
                has_persisted_segment_output(&cache, plugin.descriptor.id)
            })
            .map(|plugin| cached_segment_provider(plugin, plugins))
            .collect()
    }
    /// Loaded-only candidates for startup adoption of their exact former wasm:UUID rows.
    /// These are not advertised until output evidence is found by the manager.
    #[must_use]
    pub fn media_segment_provider_candidates(
        &self,
        plugins: &Arc<dyn PluginManager>,
    ) -> Vec<Arc<dyn ferrofin_traits::media_segments::MediaSegmentProvider>> {
        self.plugins
            .iter()
            .map(|plugin| cached_segment_provider(plugin, plugins))
            .collect()
    }

    /// Arms the `query-items` / `write-media-segments` host functions with
    /// their backing managers, and hands over the page rules saved for each
    /// plugin, so they count before the plugin has run. Called once by the
    /// composition root after the managers exist; a guest calling these before
    /// that (i.e. during its own load) gets a clean error, never a hang. A
    /// second call is a no-op.
    pub fn set_runtime_collaborators(&self, collaborators: capabilities::Collaborators) {
        if self.collaborators.get().is_some() {
            return;
        }
        for plugin in &self.plugins {
            if !plugin.may_use("set-item-links") {
                continue;
            }
            let rules = PageRules {
                item_links: item_links::saved_links(
                    &plugin.descriptor.name,
                    plugin.descriptor.id,
                    &plugin.state_path,
                ),
            };
            // Weak: the plugin's thread holds the collaborators, and with them
            // this store.
            let running = Arc::downgrade(plugin);
            collaborators.page_rules.add_plugin(
                plugin.descriptor.id,
                rules,
                Arc::new(move || {
                    running
                        .upgrade()
                        .is_some_and(|plugin| !plugin.runtime.is_dead())
                }),
            );
        }
        let _ = self.collaborators.set(collaborators);
    }

    /// The loaded plugins.
    #[must_use]
    pub fn plugins(&self) -> &[Arc<LoadedPlugin>] {
        &self.plugins
    }

    /// Projects every loaded plugin into a [`RegisteredPlugin`] for the
    /// shared `/Plugins` registry — the same projection
    /// `ferrofin_extensions::registered_plugins` does for Tier 1a. Each
    /// description ends with the contract version the plugin was built for.
    /// The unsupported files come last, so a loaded plugin keeps its id.
    #[must_use]
    pub fn registered_plugins(&self) -> Vec<RegisteredPlugin> {
        self.plugins
            .iter()
            .map(|p| {
                let mut descriptor = p.descriptor.clone();
                let interface = format!("(plugin interface {})", abi_version(p.abi));
                descriptor.description = if descriptor.description.is_empty() {
                    interface
                } else {
                    format!("{} {interface}", descriptor.description)
                };
                let mut registered = RegisteredPlugin::new(descriptor, None)
                    .with_default_config(p.default_config.clone())
                    .with_artifact(p.artifact.clone());
                for page in config_pages_for(&p.descriptor, &p.config_pages) {
                    registered = registered.with_config_page(page);
                }
                registered
            })
            .chain(self.unsupported.iter().cloned())
            .collect()
    }

    /// Builds the [`ScheduledTask`] adapters for every task every plugin
    /// advertised. Each adapter self-gates on the plugin's enabled flag at
    /// execute time (the Tier-1a pattern), so toggling needs no restart.
    #[must_use]
    pub fn scheduled_tasks(
        &self,
        plugin_manager: &Arc<dyn PluginManager>,
    ) -> Vec<Arc<dyn ScheduledTask>> {
        let mut out: Vec<Arc<dyn ScheduledTask>> = Vec::new();
        for plugin in &self.plugins {
            for task in &plugin.tasks {
                out.push(Arc::new(WasmTask {
                    key: format!("wasm-{}-{}", plugin.descriptor.id, task.id),
                    plugin: Arc::clone(plugin),
                    task: task.clone(),
                    plugin_manager: Arc::clone(plugin_manager),
                }));
            }
        }
        out
    }

    /// Subscribes every loaded plugin to the [`FORWARDED_EVENTS`] and, built
    /// for a newer contract than 0.5.0, to the [`NEWER_EVENTS`] on the event
    /// manager (`LibraryChanged` from the notifier's batches, see
    /// `bus_event`). Delivery follows the composition root's established
    /// non-blocking pattern: the consumer spawns, checks the enabled flag,
    /// and `try_send`s into the plugin's bounded queue — publication never
    /// waits on a guest.
    pub fn subscribe_events(
        &self,
        events: &dyn EventSubscriber,
        plugin_manager: &Arc<dyn PluginManager>,
    ) {
        for event_name in FORWARDED_EVENTS.into_iter().chain(NEWER_EVENTS) {
            for plugin in self.plugins.iter().filter(|p| p.receives(event_name)) {
                let plugin = Arc::clone(plugin);
                let plugin_manager = Arc::clone(plugin_manager);
                events.subscribe(
                    bus_event(event_name),
                    Arc::new(move |payload: &str| {
                        if plugin.runtime.is_dead() {
                            return consumer_done();
                        }
                        // Fast path: a fresh snapshot needs no manager read
                        // and no spawn — deliver (or skip) synchronously. This
                        // is what most events hit.
                        if let Some((enabled, config)) = plugin.cached_event_state() {
                            if enabled {
                                plugin.runtime.deliver_event(event_name, payload, config);
                            }
                            return consumer_done();
                        }
                        // Slow path (once per TTL): refresh the snapshot
                        // off-thread (the manager calls are async), then
                        // deliver.
                        let plugin = Arc::clone(&plugin);
                        let plugin_manager = Arc::clone(&plugin_manager);
                        let payload = payload.to_owned();
                        tokio::spawn(async move {
                            if let (true, config) =
                                plugin.event_state(plugin_manager.as_ref()).await
                            {
                                plugin.runtime.deliver_event(event_name, &payload, config);
                            }
                        });
                        // Plugin delivery is best-effort and must never hold up
                        // the publisher, so the slow path stays spawned.
                        consumer_done()
                    }),
                );
            }
        }
    }

    /// Sends [`USER_DATA_SAVED`] to the plugins that may have it, for each
    /// save the user-data manager reports to the answer.
    #[must_use]
    pub fn watch_state_listener(
        &self,
        plugin_manager: &Arc<dyn PluginManager>,
        user_data: &Arc<dyn ferrofin_traits::library::UserDataManager>,
    ) -> Arc<dyn ferrofin_traits::library::UserDataSaveListener> {
        Arc::new(watch_state::WatchStateListener {
            plugins: self
                .plugins
                .iter()
                .filter(|plugin| plugin.receives(USER_DATA_SAVED))
                .cloned()
                .collect(),
            plugin_manager: Arc::clone(plugin_manager),
            user_data: Arc::clone(user_data),
            turn: tokio::sync::Mutex::default(),
        })
    }
}

fn cached_segment_provider(
    plugin: &LoadedPlugin,
    plugins: &Arc<dyn PluginManager>,
) -> Arc<dyn ferrofin_traits::media_segments::MediaSegmentProvider> {
    Arc::new(
        ferrofin_providers::cached_media_segment_provider::CachedMediaSegmentProvider::new(
            plugin.descriptor.name.clone(),
            plugin.descriptor.id,
            Arc::clone(plugins),
            capabilities::segment_item_kinds(),
            plugin
                .state_path
                .with_file_name(format!("{}.segments", plugin.descriptor.id)),
        )
        .with_legacy_ids(vec![format!("wasm:{}", plugin.descriptor.id)]),
    )
}

/// Removes each `{id}.segments` directory in `plugins_dir` whose `id` is not
/// in `installed`. An uninstall used to remove that directory as a file,
/// which fails, so the cache stayed, and the plugin installed again served
/// it as its own output before analysing anything. Upstream likewise deletes
/// at startup a plugin folder its uninstall could not delete
/// (`PluginManager.LoadAssemblies`). Only the exact name the cache is written
/// under matches; a symlink or a file is never removed.
fn remove_orphaned_segment_caches(plugins_dir: &Path, installed: &[Uuid]) {
    let entries = match std::fs::read_dir(plugins_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            warn!(
                dir = %plugins_dir.display(),
                %error,
                "cannot list the wasm plugins directory; the segment caches of plugins not installed stay"
            );
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".segments"))
            .and_then(|stem| {
                Uuid::try_parse(stem)
                    .ok()
                    .filter(|id| id.to_string() == stem)
            })
        else {
            continue;
        };
        if installed.contains(&id) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        match std::fs::remove_dir_all(&path) {
            Ok(()) => info!(
                plugin_id = %id,
                path = %path.display(),
                "removed the segment cache of a wasm plugin that is not installed"
            ),
            // Another server on this data directory removed it first.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => warn!(
                plugin_id = %id,
                path = %path.display(),
                %error,
                "could not remove the segment cache of a wasm plugin that is not installed; installed again, it serves the segments it wrote before"
            ),
        }
    }
}

/// Empty directories and incomplete atomic temp files do not prove a producer role.
fn has_persisted_segment_output(cache: &Path, plugin_id: Uuid) -> bool {
    if std::fs::read(cache.join("producer.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Uuid>(&bytes).ok())
        == Some(plugin_id)
    {
        return true;
    }
    std::fs::read_dir(cache).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            path.extension()
                .is_some_and(|extension| extension == "json")
                && path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| Uuid::parse_str(stem).is_ok())
                && entry.file_type().is_ok_and(|kind| kind.is_file())
                && std::fs::read(&path).is_ok_and(|bytes| {
                    serde_json::from_slice::<Vec<ferrofin_model::media_segments::MediaSegmentDto>>(
                        &bytes,
                    )
                    .is_ok()
                })
        })
    })
}

/// Longest accepted provider-descriptor name in bytes — a dashboard display
/// string; bounded like state keys (an abuse guard, not a tuning knob).
const PROVIDER_NAME_MAX: usize = 256;

/// Why a guest-declared display name (the plugin's or its provider's) is
/// unacceptable: blank, oversized, or carrying control characters, which it
/// would smuggle into the dashboard, the logs and the runtime thread's name.
/// `None` = acceptable.
fn display_name_violation(name: &str) -> Option<String> {
    if name.trim().is_empty() {
        return Some("is empty".to_owned());
    }
    if name.len() > PROVIDER_NAME_MAX {
        return Some(format!("exceeds {PROVIDER_NAME_MAX} bytes"));
    }
    if name.chars().any(char::is_control) {
        return Some("contains control characters".to_owned());
    }
    None
}

/// What a provider is known by where its name is not shown: the ids of its
/// subtitles and lyrics and the folder of its cached similar items are made of
/// the name in lower case, the folder without what no folder can be called.
fn provider_key(name: &str) -> String {
    ferrofin_util::path_helper::get_valid_filename(&name.to_lowercase())
}

/// Why a (trimmed) declared provider name is unacceptable regardless of
/// what else is loaded: unnameable, oversized, or impersonating a built-in
/// fetcher. `None` = acceptable. The "already taken by another plugin" half
/// lives at the load loop, which is the only place that sees the full set.
fn provider_name_violation(name: &str) -> Option<String> {
    if let Some(why) = display_name_violation(name) {
        return Some(why);
    }
    if name.contains(['<', '>', '"']) {
        return Some("contains markup, which the image dialog would not escape".to_owned());
    }
    if ferrofin_providers::library_options::fetcher_names::ALL
        .iter()
        .any(|r| provider_key(r) == provider_key(name))
    {
        return Some("collides with a built-in fetcher".to_owned());
    }
    None
}

/// What a component says about itself, read by [`interrogate`].
struct Interrogated {
    id: Uuid,
    wire: bindings::types::PluginDescriptor,
    default_config: String,
    tasks: Vec<bindings::types::TaskDescriptor>,
    config_pages: Vec<bindings::types::ConfigPage>,
    web_transforms: Vec<bindings::types::WebTransform>,
    scan_targets: Vec<String>,
    provider_info: Option<bindings::types::ProviderDescriptor>,
    searches: bool,
    sources: contract::Sources,
    declared_egress: Vec<String>,
    access: access::Groups,
    page_rules: page_access::PageRules,
}

/// Calls every identity export of a fresh instance and refuses what it says
/// about itself that a load would refuse — the one interrogation the loader
/// and the install validator share, so an artifact never installs and is
/// then skipped at boot for its own answers. (The checks against the other
/// plugins — reserved, duplicate and taken provider names — need the whole
/// set and stay in the load loop.)
///
/// `artifact` is the plugin file when loading: the id-named state file is
/// armed from the descriptor on (state is local, with no exfil channel).
/// Validation passes `None` and stays stateless.
fn interrogate(
    store: &mut wasmtime::Store<HostState>,
    guest: &Guest,
    artifact: Option<&Path>,
) -> Result<Interrogated, wasmtime::Error> {
    let wire = guest.call_descriptor(store)?;
    let id: Uuid = wire.id.parse().map_err(|_| {
        wasmtime::Error::msg(format!(
            "plugin descriptor id `{}` is not a valid UUID",
            wire.id
        ))
    })?;
    if let Some(why) = display_name_violation(&wire.name) {
        return Err(wasmtime::Error::msg(format!(
            "plugin descriptor name {:?} {why}",
            wire.name
        )));
    }
    if let Some(path) = artifact {
        store.data_mut().state_path = Some(path.with_file_name(format!("{id}.state.json")));
    }
    let default_config = guest.call_default_config(store)?;
    serde_json::from_str::<serde_json::Value>(&default_config).map_err(|e| {
        wasmtime::Error::msg(format!("plugin default-config is not valid JSON: {e}"))
    })?;
    let web_transforms = guest.call_web_transforms(store)?;
    let scan_targets = guest.call_scan_targets(store)?;
    let provider_info = guest.call_provider_info(store)?;
    let mut in_use = Vec::new();
    if !web_transforms.is_empty() {
        in_use.push("web-transforms");
    }
    if !scan_targets.is_empty() {
        in_use.push("scan-targets");
    }
    let access = if let Some(names) = guest.call_declared_access(store)? {
        access_declared(&names, &in_use).map_err(wasmtime::Error::msg)?
    } else {
        if provider_info.is_none() {
            in_use.push("metadata-lookup");
        }
        access_worked_out(guest.imported_functions(), &in_use)
    };
    let page_rules = page_access::PageRules::new(&guest.call_web_access(store)?)
        .map_err(wasmtime::Error::msg)?;
    Ok(Interrogated {
        id,
        wire,
        default_config,
        tasks: guest.call_tasks(store)?,
        config_pages: guest.call_config_pages(store)?,
        web_transforms,
        scan_targets,
        provider_info,
        searches: guest.remote_search(store)?.is_some(),
        sources: guest.sources(store)?,
        declared_egress: guest.call_declared_egress(store)?,
        access,
        page_rules,
    })
}

/// The access a plugin declares by `names`, refused when an export it has
/// `in_use` is not covered.
fn access_declared(names: &[String], in_use: &[&str]) -> Result<access::Groups, String> {
    let groups = access::declared(names)?;
    let missing = in_use
        .iter()
        .filter_map(|used| access::Group::behind(used).map(|group| (*used, group)))
        .find(|(_, group)| !groups.contains(group));
    match missing {
        Some((used, group)) => Err(access::undeclared(used, group)),
        None => Ok(groups),
    }
}

/// The access of a plugin whose contract had no declaration: whatever lies
/// behind the host functions it imports, the exports it has `in_use`, and the
/// events, which every such plugin receives. So nothing it does is refused.
fn access_worked_out(imports: &[String], in_use: &[&str]) -> access::Groups {
    imports
        .iter()
        .map(String::as_str)
        .chain(in_use.iter().copied())
        .chain(FORWARDED_EVENTS)
        .filter_map(access::Group::behind)
        .collect()
}

/// What became of one plugin file.
enum LoadOutcome {
    Loaded(Box<LoadedPlugin>),
    /// Built for this contract version, which the build does not speak.
    Unsupported(String),
    /// Not loadable; the reason is logged.
    Skipped,
}

/// How the plugin list shows a file built for the unsupported contract `abi`.
/// Its name and id are inside a component that is never started, so both come
/// from the file name, which is the id for a plugin installed from a
/// repository. That id also lets the "Update Plugins" task replace the file.
fn unsupported_plugin(path: &Path, abi: &str) -> RegisteredPlugin {
    let name = path
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let descriptor = PluginDescriptor {
        id: name
            .parse()
            .unwrap_or_else(|_| ferrofin_common::extensions::get_md5(&name)),
        name,
        version: "0.0.0.0".to_owned(),
        description: format!("{}.", unsupported_reason(abi)),
        enabled: true,
        not_supported: true,
        ..PluginDescriptor::default()
    };
    RegisteredPlugin::new(descriptor, None).with_artifact(path.to_path_buf())
}

/// [`load_one`] on a thread of its own under a [`runtime::CallWatch`],
/// logging why a file is skipped. A guest call that outlives its deadline
/// plus the grace (stuck in a host function) skips that file and abandons
/// its thread, so one plugin can never hold up boot. A panic while loading
/// one file skips that file, never the batch: the runtime thread is spawned
/// last, so a panic leaves nothing running, and load-time guest calls cannot
/// fetch or reach the collaborators, so no shared lock is held mid-panic.
/// (The panic hook logs the panic itself.)
fn load_one_guarded(
    engine: &Engine,
    linker: &Arc<Linker<HostState>>,
    path: &Path,
    settings: &WasmSettings,
    http: &Arc<capabilities::GuestHttp>,
    collaborators: &Arc<std::sync::OnceLock<capabilities::Collaborators>>,
) -> LoadOutcome {
    let watch = settings.call_watch();
    let outcome = runtime::run_watched(&watch, {
        let (engine, linker, path) = (engine.clone(), Arc::clone(linker), path.to_path_buf());
        let (settings, http) = (settings.clone(), Arc::clone(http));
        let (collaborators, watch) = (Arc::clone(collaborators), Arc::clone(&watch));
        move || {
            load_one(
                &engine,
                &linker,
                &path,
                &settings,
                &http,
                &collaborators,
                watch,
            )
        }
    });
    match outcome {
        Ok(Ok(loaded)) => return LoadOutcome::Loaded(Box::new(loaded)),
        Ok(Err(Refused::Unsupported(abi))) => {
            error!(
                path = %path.display(),
                reason = unsupported_reason(&abi),
                "wasm plugin not started"
            );
            return LoadOutcome::Unsupported(abi);
        }
        Ok(Err(Refused::Broken(err))) => {
            error!(
                path = %path.display(),
                error = format!("{err:#}"),
                supported = ?SUPPORTED_ABIS,
                "failed to load wasm plugin; skipping this file"
            );
        }
        Err(runtime::Unwatched::Lost) => {
            error!(
                path = %path.display(),
                grace_secs = settings.call_grace_secs,
                "wasm plugin did not finish loading within its call deadline plus the \
                 grace; skipping this file and abandoning its thread"
            );
        }
        Err(runtime::Unwatched::Panicked) => {
            error!(
                path = %path.display(),
                "loading this wasm plugin panicked; skipping this file"
            );
        }
        Err(runtime::Unwatched::NoThread(err)) => {
            error!(
                path = %path.display(),
                error = %err,
                "no thread to load this wasm plugin on; skipping this file"
            );
        }
    }
    LoadOutcome::Skipped
}

/// Tells the administrator which internet hosts a plugin may contact.
fn log_egress(path: &Path, egress: &capabilities::EgressPolicy, declared: &[String]) {
    if egress.allow_any {
        warn!(
            plugin = %path.display(),
            "plugin declares UNRESTRICTED public egress (`*`) — it may contact \
             any internet host; install only if you trust it"
        );
    } else if !declared.is_empty() {
        info!(
            plugin = %path.display(),
            hosts = ?declared,
            "plugin declared public-egress allowlist"
        );
    }
}

/// Compiles, instantiates and interrogates a single component file.
fn load_one(
    engine: &Engine,
    linker: &Arc<Linker<HostState>>,
    path: &Path,
    settings: &WasmSettings,
    http: &Arc<capabilities::GuestHttp>,
    collaborators: &Arc<std::sync::OnceLock<capabilities::Collaborators>>,
    watch: Arc<runtime::CallWatch>,
) -> Result<LoadedPlugin, Refused> {
    let component = Component::from_file(engine, path)?;
    let guest = GuestPre::new(engine, linker, &component)?;
    let abi = guest.abi();
    let spec = InstanceSpec {
        engine: engine.clone(),
        guest,
        plugin_name: path.file_stem().map_or_else(
            || "unknown".to_owned(),
            |s| s.to_string_lossy().into_owned(),
        ),
        plugin_id: String::new(), // filled from the descriptor below
        memory_limit_bytes: settings.memory_limit_mb as usize * 1024 * 1024,
        timeout_ticks: u64::from(settings.call_timeout_secs),
        watch,
        http: Arc::clone(http),
        // Loading calls (`descriptor` etc.) run before the id is known, so
        // the safe default applies; the real grant is applied below.
        private_http_allowed: false,
        collaborators: Arc::clone(collaborators),
        state_path: None, // id-derived; set below once the descriptor is read
        // Load-time calls can't fetch at all; the real policy is read below.
        egress: Arc::new(capabilities::EgressPolicy::default()),
        groups: access::Groups::new(), // likewise
        state_total_cap: settings.state_limit_mb as usize * 1024 * 1024,
        write_content_cap: settings.write_content_mb as usize * 1024 * 1024,
        subtitle_extract_cap: settings.subtitle_extract_mb as usize * 1024 * 1024,
    };

    let (mut store, guest) = spec.instantiate(String::from("{}"))?;
    let Interrogated {
        id,
        wire,
        default_config,
        tasks,
        config_pages,
        web_transforms,
        scan_targets,
        provider_info,
        searches,
        sources,
        declared_egress,
        access,
        page_rules,
    } = interrogate(&mut store, &guest, Some(path))?;
    let state_path = path.with_file_name(format!("{id}.state.json"));
    let egress = Arc::new(capabilities::EgressPolicy::parse(&declared_egress));
    log_egress(path, &egress, &declared_egress);

    let descriptor = PluginDescriptor {
        id,
        name: wire.name.clone(),
        version: wire.version,
        description: wire.description,
        enabled: true, // the plugin manager overlays persisted state
        has_image: false,
        can_uninstall: false,
        configuration_file_name: None,
        not_supported: false,
    };

    let http = http_client_for(settings, id, spec.http)?;

    // Re-tag the spec with the real identity + its private-HTTP grant, then
    // hand the warm instance to its runtime thread.
    let spec = InstanceSpec {
        plugin_name: wire.name,
        plugin_id: id.to_string(),
        http: Arc::clone(&http),
        private_http_allowed: settings.allows_private_http(id),
        state_path: Some(state_path.clone()),
        egress: Arc::clone(&egress),
        groups: access.clone(),
        ..spec
    };
    // The already-made calls used the placeholder identity in HostState; fix
    // the live store's copy too so guest log lines carry the real name and
    // the real network grant.
    store.data_mut().plugin_name.clone_from(&spec.plugin_name);
    store.data_mut().plugin_id.clone_from(&spec.plugin_id);
    store.data_mut().http = Arc::clone(&http);
    store.data_mut().private_http_allowed = spec.private_http_allowed;
    store.data_mut().egress = Arc::clone(&egress);
    store.data_mut().groups.clone_from(&access);
    let private_http_allowed = spec.private_http_allowed;

    let runtime = runtime::spawn(spec, store, guest, settings.event_queue_capacity as usize);

    let image_types = provider_info
        .as_ref()
        .map_or_default(|info| declared_image_types(&descriptor, &info.image_types));

    Ok(LoadedPlugin {
        descriptor,
        abi,
        default_config: default_config.into_bytes(),
        tasks,
        config_pages,
        web_transforms,
        scan_targets,
        provider_info,
        image_types,
        searches,
        sources,
        artifact: path.to_path_buf(),
        state_path,
        egress,
        access,
        page_rules,
        private_http_allowed,
        http,
        runtime,
        event_cache: std::sync::Mutex::new(None),
    })
}

/// Epoch-ticker threads whose loop has not ended, that is whose engine may
/// still be alive.
static LIVE_EPOCH_TICKERS: AtomicUsize = AtomicUsize::new(0);

/// How many epoch-ticker threads in this process have not yet found their
/// engine gone: a test seam for `tests/idle_host.rs`. Counted from before
/// each thread starts, where sampling `/proc/self/task` can miss one (a
/// thread that exits mid-listing hides the one after it). Not a public API.
#[doc(hidden)]
#[must_use]
pub fn live_epoch_tickers_for_test() -> usize {
    LIVE_EPOCH_TICKERS.load(Ordering::Relaxed)
}

/// Builds the shared wasm runtime pieces: an epoch-ticked engine (weak-held
/// by its ticker thread) and the world+WASI linker. Shared by
/// [`WasmPluginHost::load`] and [`WasmArtifactValidator`] so they can never
/// drift. The guest HTTP client is built separately
/// ([`build_guest_http_client`]) because `reqwest::blocking::Client`
/// construction panics inside an async runtime context — callers must build
/// it on a blocking thread.
fn build_runtime_parts(
    settings: &WasmSettings,
) -> Result<(Engine, Arc<Linker<HostState>>), ServiceError> {
    let _ = settings; // engine construction has no tunables today
    let mut config = WasmConfig::new();
    config.epoch_interruption(true);
    let engine = Engine::new(&config)
        .map_err(|e| ServiceError::backend(format!("wasm engine init failed: {e:#}")))?;

    // One ticker advances the epoch for every plugin of this engine.
    // 1 tick == 1 second == the unit of FERROFIN_WASM_CALL_TIMEOUT_SECS.
    // The ticker holds only a WEAK engine handle: when the last real handle
    // drops, the upgrade fails and the thread exits instead of pinning the
    // engine and its compiled code forever.
    {
        let engine = engine.weak();
        // Counted before the thread exists, so no reader can miss it.
        LIVE_EPOCH_TICKERS.fetch_add(1, Ordering::Relaxed);
        std::thread::Builder::new()
            .name("wasm-epoch-ticker".to_owned())
            .spawn(move || {
                loop {
                    std::thread::sleep(EPOCH_TICK);
                    let Some(engine) = engine.upgrade() else {
                        break;
                    };
                    engine.increment_epoch();
                }
                LIVE_EPOCH_TICKERS.fetch_sub(1, Ordering::Relaxed);
            })
            .inspect_err(|_| {
                LIVE_EPOCH_TICKERS.fetch_sub(1, Ordering::Relaxed);
            })
            .expect("spawning the wasm epoch ticker cannot fail");
    }

    // Each version's interfaces have their own name, so they never collide.
    let mut linker: Linker<HostState> = Linker::new(&engine);
    bindings::Plugin::add_to_linker::<HostState, HasSelf<HostState>>(&mut linker, |state| state)
        .and_then(|()| {
            bindings::v0_5::Plugin::add_to_linker::<HostState, HasSelf<HostState>>(
                &mut linker,
                |state| state,
            )
        })
        .map_err(|e| ServiceError::backend(format!("wasm linker setup failed: {e:#}")))?;
    // Locked-down WASI so std guests link (the ctx grants nothing — see
    // HostState).
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker)
        .map_err(|e| ServiceError::backend(format!("wasi linker setup failed: {e:#}")))?;
    // …then shadow its monotonic clock, whose waits would outlast the call
    // deadline (see DeadlineClocks).
    linker.allow_shadowing(true);
    wasmtime_wasi::p2::bindings::clocks::monotonic_clock::add_to_linker::<
        HostState,
        bindings::DeadlineClocks,
    >(&mut linker, bindings::DeadlineClocks::view)
    .map_err(|e| ServiceError::backend(format!("wasi clock linker setup failed: {e:#}")))?;
    linker.allow_shadowing(false);
    let linker = Arc::new(linker);

    Ok((engine, linker))
}

/// The HTTP clients of plugin `id`: its own when the admin listed private
/// destinations for it, else the `shared` ones. MUST run on a blocking thread
/// ([`build_guest_http_client`]).
fn http_client_for(
    settings: &WasmSettings,
    id: Uuid,
    shared: Arc<capabilities::GuestHttp>,
) -> Result<Arc<capabilities::GuestHttp>, wasmtime::Error> {
    let private = settings.private_destinations(id);
    if private.is_empty() {
        return Ok(shared);
    }
    Ok(build_guest_http_client(settings, private)?)
}

/// The guest HTTP clients ([`capabilities::GuestHttp`]): call-timeout bound,
/// redirects off, private destinations but `private` refused. MUST be
/// built on a blocking thread — `reqwest::blocking::Client` construction (and
/// drop) panics inside an async runtime context.
fn build_guest_http_client(
    settings: &WasmSettings,
    private: PrivateAllowList,
) -> Result<Arc<capabilities::GuestHttp>, ServiceError> {
    capabilities::GuestHttp::new(
        std::time::Duration::from_secs(u64::from(settings.call_timeout_secs)),
        private,
    )
    .map(Arc::new)
    .map_err(|e| ServiceError::backend(format!("wasm http client init: {e}")))
}

/// Projects a plugin's authored settings pages into the shared registry
/// shape — or, when the guest ships none, a synthesized generic JSON editor
/// over its configuration, so every WASM plugin is configurable from the
/// dashboard (jellyfin-web only shows a Settings button for plugins with a
/// page carrying their `PluginId`).
fn config_pages_for(
    descriptor: &PluginDescriptor,
    authored: &[bindings::types::ConfigPage],
) -> Vec<PluginConfigPage> {
    // Guest page bytes are held resident and cloned per (anonymous) request
    // to `GET /web/ConfigurationPage`, so they must be bounded at load —
    // otherwise a hostile plugin turns that endpoint into an unauthenticated
    // memory amplifier. Hardcoded like the manifest cap: real plugin pages
    // are tens of KB, so these are abuse guards, not tuning knobs.
    const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
    const MAX_PLUGIN_PAGES_BYTES: usize = 16 * 1024 * 1024;
    let mut total = 0usize;
    let kept: Vec<PluginConfigPage> = authored
        .iter()
        .filter(|page| {
            let within = page.content.len() <= MAX_PAGE_BYTES
                && total + page.content.len() <= MAX_PLUGIN_PAGES_BYTES;
            if within {
                total += page.content.len();
            } else {
                tracing::warn!(
                    plugin = %descriptor.id,
                    page = %page.name,
                    bytes = page.content.len(),
                    "wasm plugin settings page exceeds the size cap; dropping it"
                );
            }
            within
        })
        .map(|page| PluginConfigPage {
            name: page.name.clone(),
            bytes: page.content.clone(),
            enable_in_main_menu: page.enable_in_main_menu,
            content_type: None,
            display_name: None,
            menu_icon: None,
        })
        .collect();
    if kept.is_empty() {
        // No usable authored page (none shipped, or all oversized) — the
        // synthesized editor keeps the plugin configurable either way.
        return vec![fallback_config_page(descriptor)];
    }
    kept
}

/// The synthesized settings page: the canonical jellyfin-web plugin-page
/// shape (`data-role="page"` root + inline script using the `ApiClient` /
/// `Dashboard` globals) wrapping a JSON editor over the plugin's config —
/// loaded via `ApiClient.getPluginConfiguration` and saved via
/// `ApiClient.updatePluginConfiguration`, exactly like an authored page.
///
/// The page name is `wasm-settings-{id}` — unique per plugin and stable, so
/// dashboard bookmarks survive restarts.
fn fallback_config_page(descriptor: &PluginDescriptor) -> PluginConfigPage {
    // The id is a validated UUID (safe to embed raw); the display name is
    // guest-supplied and must be escaped for the HTML context.
    let id = descriptor.id;
    let title = escape_html(&descriptor.name);
    let html = format!(
        r#"<div id="wasmConfig-{id}" data-role="page" class="page type-interior pluginConfigurationPage">
  <div data-role="content"><div class="content-primary">
    <form class="wasmConfigForm">
      <h1>{title}</h1>
      <p>This plugin ships no settings page of its own; edit its configuration JSON directly.</p>
      <div class="inputContainer">
        <textarea is="emby-textarea" class="textarea-mono wasmConfigJson" rows="16" spellcheck="false" style="width:100%;font-family:monospace;"></textarea>
      </div>
      <button is="emby-button" type="submit" class="raised button-submit block"><span>Save</span></button>
    </form>
  </div></div>
  <script type="text/javascript">
  (function () {{
    var pluginId = '{id}';
    var page = document.querySelector('#wasmConfig-{id}');
    page.addEventListener('pageshow', function () {{
      Dashboard.showLoadingMsg();
      ApiClient.getPluginConfiguration(pluginId).then(function (config) {{
        page.querySelector('.wasmConfigJson').value = JSON.stringify(config, null, 2);
        Dashboard.hideLoadingMsg();
      }}).catch(Dashboard.processErrorResponse);
    }});
    page.querySelector('.wasmConfigForm').addEventListener('submit', function (e) {{
      e.preventDefault();
      var parsed;
      try {{
        parsed = JSON.parse(page.querySelector('.wasmConfigJson').value);
      }} catch (err) {{
        Dashboard.alert('Configuration must be valid JSON: ' + err.message);
        return false;
      }}
      Dashboard.showLoadingMsg();
      ApiClient.updatePluginConfiguration(pluginId, parsed).then(
        Dashboard.processPluginConfigurationUpdateResult
      ).catch(Dashboard.processErrorResponse);
      return false;
    }});
  }})();
  </script>
</div>
"#
    );
    PluginConfigPage {
        name: format!("wasm-settings-{id}"),
        bytes: html.into_bytes(),
        enable_in_main_menu: false,
        content_type: None,
        display_name: None,
        menu_icon: None,
    }
}

/// Minimal HTML text-context escaping for guest-supplied strings embedded
/// in the synthesized page.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// The install-time artifact validator: proves a downloaded `.wasm` is a
/// loadable `ferrofin:plugin` component and reports its self-declared id,
/// in a throwaway store with the standard limits. The store's capability
/// cell is never armed and `http-fetch` is denied during load, so the
/// artifact is **network-mute** while being validated — a malicious
/// component cannot phone home from its `descriptor` export.
pub struct WasmArtifactValidator {
    /// Built lazily on the first validation's blocking thread —
    /// `reqwest::blocking::Client` construction panics in async contexts,
    /// and `new()` is called from the (async) composition root.
    http: Arc<std::sync::OnceLock<Arc<capabilities::GuestHttp>>>,
    settings: WasmSettings,
}

impl WasmArtifactValidator {
    /// Builds a validator that holds nothing until it is used: each
    /// validation builds its own engine (the plugin host's construction, via
    /// the shared builder) and drops it after, and the blocking HTTP client is
    /// built on the first validation's thread. Safe to call from async
    /// contexts.
    #[must_use]
    pub fn new(settings: &WasmSettings) -> Self {
        Self {
            http: Arc::new(std::sync::OnceLock::new()),
            settings: settings.clone(),
        }
    }
}

#[async_trait]
impl ferrofin_traits::plugins::PluginArtifactValidator for WasmArtifactValidator {
    fn supported_abis(&self) -> &[&str] {
        &SUPPORTED_ABIS
    }

    async fn validate(
        &self,
        bytes: &[u8],
    ) -> Result<ferrofin_traits::plugins::ValidatedArtifact, ServiceError> {
        let http_cell = Arc::clone(&self.http);
        let settings = self.settings.clone();
        let bytes = bytes.to_vec();
        // Compilation + the descriptor call are CPU-bound guest work — off
        // the async workers, exactly like the plugin runtime threads. They
        // run on a watched thread of their own, so an artifact stuck in a
        // host function is rejected instead of holding the install forever.
        tokio::task::spawn_blocking(move || {
            let watch = settings.call_watch();
            let grace = settings.call_grace_secs;
            runtime::run_watched(&watch, {
                let watch = Arc::clone(&watch);
                move || validate_on_this_thread(&http_cell, &settings, &bytes, watch)
            })
            .unwrap_or_else(|why| match why {
                runtime::Unwatched::Lost => {
                    warn!(
                        grace_secs = grace,
                        "wasm artifact validation outlived its call deadline plus the grace; \
                         artifact refused and its thread abandoned"
                    );
                    Err(ServiceError::invalid_input(format!(
                        "artifact did not answer within the plugin call deadline plus the \
                         {grace} s grace"
                    )))
                }
                runtime::Unwatched::Panicked => {
                    Err(ServiceError::backend("validation task failed: it panicked"))
                }
                runtime::Unwatched::NoThread(e) => Err(ServiceError::backend(format!(
                    "validation task failed: {e}"
                ))),
            })
        })
        .await
        .map_err(|e| ServiceError::backend(format!("validation task failed: {e}")))?
    }
}

/// [`WasmArtifactValidator::validate`]'s work, on the thread
/// [`runtime::run_watched`] gives it.
fn validate_on_this_thread(
    http_cell: &std::sync::OnceLock<Arc<capabilities::GuestHttp>>,
    settings: &WasmSettings,
    bytes: &[u8],
    watch: Arc<runtime::CallWatch>,
) -> Result<ferrofin_traits::plugins::ValidatedArtifact, ServiceError> {
    // Dropped when this returns, which ends its epoch-ticker thread.
    let (engine, linker) = build_runtime_parts(settings)?;
    // Blocking thread: safe place to build the blocking client.
    let http = if let Some(client) = http_cell.get() {
        Arc::clone(client)
    } else {
        let client = build_guest_http_client(settings, PrivateAllowList::default())?;
        let _ = http_cell.set(Arc::clone(&client));
        client
    };
    let component = Component::new(&engine, bytes).map_err(|e| {
        ServiceError::invalid_input(format!(
            "artifact is not a valid WebAssembly component: {e:#}"
        ))
    })?;
    let does_not_instantiate = |e: wasmtime::Error| {
        ServiceError::invalid_input(format!(
            "artifact does not instantiate as a ferrofin:plugin component: {e:#}"
        ))
    };
    let guest = GuestPre::new(&engine, &linker, &component).map_err(|refused| match refused {
        Refused::Unsupported(abi) => ServiceError::invalid_input(unsupported_reason(&abi)),
        Refused::Broken(e) => does_not_instantiate(e),
    })?;
    let spec = InstanceSpec {
        engine,
        guest,
        plugin_name: "install-validation".to_owned(),
        plugin_id: String::new(),
        memory_limit_bytes: settings.memory_limit_mb as usize * 1024 * 1024,
        timeout_ticks: u64::from(settings.call_timeout_secs),
        watch,
        http,
        private_http_allowed: false,
        state_path: None, // validation is throwaway — no persistence
        egress: Arc::new(capabilities::EgressPolicy::default()),
        groups: access::Groups::new(),
        state_total_cap: settings.state_limit_mb as usize * 1024 * 1024,
        write_content_cap: settings.write_content_mb as usize * 1024 * 1024,
        subtitle_extract_cap: settings.subtitle_extract_mb as usize * 1024 * 1024,
        // Never armed: query-items/write-media-segments/http-fetch
        // all refuse during validation.
        collaborators: Arc::new(std::sync::OnceLock::new()),
    };
    let (mut store, guest) = spec
        .instantiate(String::from("{}"))
        .map_err(does_not_instantiate)?;
    let Interrogated {
        id,
        declared_egress,
        provider_info,
        access,
        ..
    } = interrogate(&mut store, &guest, None).map_err(|e| {
        ServiceError::invalid_input(format!("artifact interrogation failed: {e:#}"))
    })?;
    // Refuse an unacceptable provider name AT INSTALL, not at the
    // next boot — otherwise the admin sees "installed" and then a
    // silently absent provider. (The "taken by another loaded
    // plugin" half can only be checked at load; this covers the
    // reserved/empty/oversized violations.)
    if let Some(info) = &provider_info
        && let Some(why) = provider_name_violation(info.name.trim())
    {
        return Err(ServiceError::invalid_input(format!(
            "artifact declares provider name `{}`, which {why}",
            info.name.trim()
        )));
    }
    Ok(ferrofin_traits::plugins::ValidatedArtifact {
        id,
        declared_egress,
        access: access.iter().map(|group| group.name().to_owned()).collect(),
    })
}

/// The [`DynamicMetadataProvider`] adapter for one loaded plugin: converts
/// the scanner's lookup into the guest's `metadata-lookup` export and back.
///
/// [`DynamicMetadataProvider`]: ferrofin_traits::providers::DynamicMetadataProvider
struct WasmMetadataProvider {
    plugin: Arc<LoadedPlugin>,
    collaborators: Arc<std::sync::OnceLock<capabilities::Collaborators>>,
    /// Short-lived (enabled, config) snapshot so a 100k-item scan does one
    /// flag/config read per interval instead of two per item. The TTL only
    /// delays a mid-scan dashboard toggle taking effect — never correctness.
    gate_cache: std::sync::Mutex<Option<(std::time::Instant, bool, String)>>,
    /// The answer fields a value was dropped from since the start
    /// ([`Self::drop_value`]).
    dropped: std::sync::Mutex<std::collections::HashSet<&'static str>>,
    /// Operator cap on one artwork candidate (`FERROFIN_WASM_IMAGE_DOWNLOAD_MB`).
    image_download_cap: usize,
    /// Operator bound on one artwork GET (`FERROFIN_WASM_IMAGE_TIMEOUT_SECS`).
    image_download_timeout: std::time::Duration,
    /// Operator cap on one subtitle or lyrics file, in bytes
    /// (`FERROFIN_WASM_WRITE_CONTENT_MB`).
    content_cap: usize,
}

/// How long a [`WasmMetadataProvider`] trusts its (enabled, config)
/// snapshot before re-reading. Seconds-scale: any value ≫ per-item cost and
/// ≪ human toggle latency works; not worth a setting.
const METADATA_GATE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// The most people one [`WasmMetadataProvider`] answer credits, as
/// `metadata-result.people` tells plugins: each is a row and maybe a photo
/// download, and TheMovieDb's longest casts are cut far shorter.
const MAX_CREDITED_PEOPLE: usize = 200;

/// The most external ids it takes of one of those people, each a row, and of
/// one search result.
const MAX_LISTED_IDS: usize = 50;

/// The most results one Identify search takes from a plugin, as
/// `remote-search` tells plugins: an administrator picks one by eye.
const MAX_SEARCH_RESULTS: usize = 50;

/// The most images of one type one `remote-images` answer offers, as the export
/// tells plugins: the library takes the first that fits.
const MAX_OFFERED_IMAGES: usize = 50;

/// The image types a provider supplies: upstream's `_singularImages`
/// (`ItemImageProvider.cs`) and backdrops. A chapter's comes from its video.
const PROVIDED_IMAGE_TYPES: [ImageType; 10] = [
    ImageType::Primary,
    ImageType::Art,
    ImageType::Backdrop,
    ImageType::Banner,
    ImageType::Logo,
    ImageType::Thumb,
    ImageType::Disc,
    ImageType::Box,
    ImageType::BoxRear,
    ImageType::Menu,
];

/// The image types `plugin` declares by `names`, each once and without the
/// names of no such type.
fn declared_image_types(plugin: &PluginDescriptor, names: &[String]) -> Vec<ImageType> {
    let mut types = Vec::new();
    let mut unknown = names.iter().filter(|name| {
        let kind = PROVIDED_IMAGE_TYPES
            .into_iter()
            .find(|kind| format!("{kind:?}") == **name);
        types.extend(kind.filter(|kind| !types.contains(kind)));
        kind.is_none()
    });
    let first_unknown = unknown.next();
    let others = unknown.count();
    if let Some(name) = first_unknown {
        warn!(
            plugin = plugin.name,
            plugin_id = %plugin.id,
            name,
            others,
            "wasm plugin declares image types no provider supplies; ignoring them"
        );
    }
    types
}

/// The images a guest offers of the `types` its plugin declares, without those
/// that cannot be used (see [`answered`]), in the order every provider's are
/// taken for a library in `language` (upstream's `ProviderManager.GetImages`).
fn offered_images(
    offered: Vec<bindings::types::ImageCandidate>,
    types: &[ImageType],
    language: &str,
    may_name_host: impl Fn(&str) -> bool,
    dropped: impl Fn(&'static str, &str),
) -> Vec<ferrofin_model::providers::RemoteImageInfo> {
    let mut images: Vec<ferrofin_model::providers::RemoteImageInfo> = Vec::new();
    for image in offered {
        let Some(kind) = types
            .iter()
            .copied()
            .find(|kind| format!("{kind:?}") == image.kind)
        else {
            dropped("kind", "an image type the plugin does not declare");
            continue;
        };
        if images.iter().filter(|other| other.type_ == kind).count() >= MAX_OFFERED_IMAGES {
            dropped("remote-images", "more than 50 images of a type");
            continue;
        }
        let Some(url) = answered_image("url", Some(image.url), &may_name_host, &dropped) else {
            continue;
        };
        images.push(ferrofin_model::providers::RemoteImageInfo {
            type_: kind,
            url: Some(url.into()),
            width: image.width.and_then(|width| i32::try_from(width).ok()),
            height: image.height.and_then(|height| i32::try_from(height).ok()),
            language: image.language.filter(|language| {
                let code = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
                let is_code = language.chars().all(code);
                if !is_code {
                    dropped("language", "not a language code");
                }
                is_code
            }),
            ..Default::default()
        });
    }
    order_by_language_descending(&mut images, language, |image| {
        (image.language.as_deref(), None, None)
    });
    images
}

/// A date of a plugin's answer: a full RFC 3339 time, or a plain `YYYY-MM-DD`,
/// midnight UTC as every provider's plain date. The year is one a .NET client's
/// `DateTime` holds.
fn answered_date(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{DateTime, Datelike as _};
    let text = text.trim();
    DateTime::parse_from_rfc3339(text)
        .or_else(|_| DateTime::parse_from_rfc3339(&format!("{text}T00:00:00Z")))
        .map(|date| date.to_utc())
        .ok()
        .filter(|date| (1..=9999).contains(&date.year()))
}

/// The date of a plugin's answer in `field`, with one that is no date told to
/// `dropped`.
fn answered_day(
    field: &'static str,
    text: Option<String>,
    dropped: impl Fn(&'static str, &str),
) -> Option<chrono::DateTime<chrono::Utc>> {
    let text = text.filter(|text| !text.trim().is_empty())?;
    let date = answered_date(&text);
    if date.is_none() {
        dropped(field, "not a YYYY-MM-DD or RFC 3339 date");
    }
    date
}

impl WasmMetadataProvider {
    /// Whether the plugin may contact `host` itself.
    fn may_name_host(&self, host: &str) -> bool {
        capabilities::may_name_host(
            &self.plugin.http,
            self.plugin.private_http_allowed,
            &self.plugin.egress,
            host,
        )
    }

    /// The shared per-item gate: `None` while the collaborators are unarmed
    /// or the plugin is disabled, otherwise the fresh config JSON to hand
    /// the guest. Snapshot-cached per [`METADATA_GATE_CACHE_TTL`].
    async fn gate(&self) -> Result<Option<String>, ServiceError> {
        let Some(cx) = self.collaborators.get() else {
            return Ok(None);
        };
        let cached = self
            .gate_cache
            .lock()
            .expect("gate cache lock poisoned")
            .clone()
            .filter(|(at, _, _)| at.elapsed() < METADATA_GATE_CACHE_TTL);
        let (enabled, config) = if let Some((_, enabled, config)) = cached {
            (enabled, config)
        } else {
            let enabled = cx
                .plugins
                .get_plugin(self.plugin.descriptor.id)
                .await?
                .is_some_and(|d| d.enabled);
            let config = cx
                .plugins
                .get_plugin_configuration(self.plugin.descriptor.id)
                .await
                .map_or_else(
                    |_| String::from("{}"),
                    |bytes| String::from_utf8_lossy(&bytes).into_owned(),
                );
            *self.gate_cache.lock().expect("gate cache lock poisoned") =
                Some((std::time::Instant::now(), enabled, config.clone()));
            (enabled, config)
        };
        Ok(enabled.then_some(config))
    }

    /// Whether the plugin takes part: it is enabled, as far as that can be told.
    async fn takes_part(&self) -> bool {
        matches!(self.gate().await, Ok(Some(_)))
    }

    /// Whether items of `kind` are among those it is a provider for.
    fn serves(&self, kind: ferrofin_model::data::BaseItemKind) -> bool {
        self.plugin.provider_info.as_ref().is_some_and(|info| {
            let kind = format!("{kind:?}");
            info.supported_kinds.contains(&kind)
        })
    }

    /// Logs that a value of the guest's answer cannot be used: a warning the
    /// first time for each `field`, then `debug`, as a plugin that gets one
    /// wrong gets it wrong for every item of a scan.
    fn drop_value(
        &self,
        item_id: Option<&tracing::field::DisplayValue<Uuid>>,
        field: &'static str,
        why: &str,
    ) {
        let plugin = self.plugin.descriptor.id;
        let name = &self.plugin.descriptor.name;
        let first = self
            .dropped
            .lock()
            .expect("dropped fields lock poisoned")
            .insert(field);
        if first {
            warn!(%plugin, name, item_id, field, why, "part of a wasm plugin's answer cannot be used; more for this field goes to debug");
        } else {
            debug!(%plugin, name, item_id, field, why, "part of a wasm plugin's answer cannot be used");
        }
    }
}

/// The most text one metadata answer may hold, in bytes: as much as one value a
/// plugin saves. It is stored with the item.
const MAX_ANSWERED_TEXT: usize = 1024 * 1024;

/// `offer`, unless its text is over [`MAX_ANSWERED_TEXT`], which `dropped` is
/// told of.
fn of_storable_size(
    offer: Option<bindings::types::MetadataResult>,
    dropped: impl Fn(&'static str, &str),
) -> Option<bindings::types::MetadataResult> {
    let found = offer?;
    let single = [
        &found.name,
        &found.original_title,
        &found.sort_name,
        &found.overview,
        &found.tagline,
        &found.official_rating,
    ];
    let people = found.people.iter();
    let ids = people.clone().flat_map(|person| &person.provider_ids);
    let texts = single
        .into_iter()
        .flatten()
        .chain(found.genres.iter().chain(&found.studios).chain(&found.tags))
        .chain(
            people
                .flat_map(|person| [Some(&person.name), person.role.as_ref(), Some(&person.kind)])
                .flatten(),
        )
        .chain(
            found
                .provider_ids
                .iter()
                .chain(ids)
                .flat_map(|(provider, id)| [provider, id]),
        );
    // One more for each: a list is stored with a separator, for an empty text too.
    if texts.map(|text| text.len() + 1).sum::<usize>() > MAX_ANSWERED_TEXT {
        dropped("answer", "more than 1 MiB of text");
        return None;
    }
    Some(found)
}

/// The guest's answer as the scanner folds it, without the values that cannot
/// be used, each of which `dropped` is told of: the field, then why.
///
/// `may_name_host` says whether the plugin may contact a host itself. The
/// server downloads a person's photo on the plugin's word, so only from there,
/// and any text but an `http(s)` address would be read as a file on this
/// machine.
fn answered(
    found: bindings::types::MetadataResult,
    may_name_host: impl Fn(&str) -> bool,
    dropped: impl Fn(&'static str, &str),
) -> ferrofin_traits::providers::DynamicMetadataResult {
    let date = |field, text| answered_day(field, text, &dropped);
    if found.people.len() > MAX_CREDITED_PEOPLE {
        dropped("people", "more than 200 people");
    }
    ferrofin_traits::providers::DynamicMetadataResult {
        name: found.name,
        original_title: found.original_title,
        sort_name: found.sort_name,
        overview: found.overview,
        tagline: found.tagline,
        production_year: found.production_year,
        premiere_date: date("premiere-date", found.premiere_date),
        end_date: date("end-date", found.end_date),
        community_rating: found.community_rating,
        critic_rating: found.critic_rating,
        official_rating: found.official_rating,
        genres: found.genres,
        studios: found.studios,
        tags: found.tags,
        provider_ids: found.provider_ids,
        people: found
            .people
            .into_iter()
            .take(MAX_CREDITED_PEOPLE)
            .map(|person| ferrofin_traits::providers::DynamicPerson {
                name: person.name,
                role: person.role,
                kind: person.kind,
                provider_ids: person
                    .provider_ids
                    .into_iter()
                    .take(MAX_LISTED_IDS)
                    .collect(),
                image_url: answered_image("image-url", person.image_url, &may_name_host, &dropped)
                    .map(String::from),
            })
            .collect(),
    }
}

/// The image address in `field` of a plugin's answer: `http` or `https`, on a
/// host `may_name_host` allows the plugin.
fn answered_image(
    field: &'static str,
    text: Option<String>,
    may_name_host: impl Fn(&str) -> bool,
    dropped: impl Fn(&'static str, &str),
) -> Option<reqwest::Url> {
    let text = text.filter(|text| !text.trim().is_empty())?;
    let url = reqwest::Url::parse(&text)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"));
    let Some(url) = url else {
        dropped(field, "not an http or https address");
        return None;
    };
    if !url.host_str().is_some_and(may_name_host) {
        dropped(field, "on a host the plugin does not declare");
        return None;
    }
    Some(url)
}

/// The guest's search results as the Identify dialog lists them, without the
/// values that cannot be used (see [`answered`]).
fn search_results(
    found: Vec<bindings::types::SearchResult>,
    may_name_host: impl Fn(&str) -> bool,
    dropped: impl Fn(&'static str, &str),
) -> Vec<ferrofin_model::providers::RemoteSearchResult> {
    if found.len() > MAX_SEARCH_RESULTS {
        dropped("results", "more than 50 results");
    }
    found
        .into_iter()
        .take(MAX_SEARCH_RESULTS)
        .filter(|result| {
            let named = !result.name.trim().is_empty();
            if !named {
                dropped("name", "a search result without a title");
            }
            named
        })
        .map(|result| ferrofin_model::providers::RemoteSearchResult {
            name: Some(result.name),
            production_year: result.production_year,
            overview: result.overview,
            premiere_date: answered_day("premiere-date", result.premiere_date, &dropped),
            image_url: answered_image("image-url", result.image_url, &may_name_host, &dropped)
                .and_then(|url| ferrofin_util::source_url::page_address(url.as_str())),
            provider_ids: Some(
                result
                    .provider_ids
                    .into_iter()
                    .take(MAX_LISTED_IDS)
                    .collect(),
            ),
            ..Default::default()
        })
        .collect()
}

/// Projects a scanner lookup into the wire [`ItemSummary`] a scan offer
/// carries — what identifies the item only; the plugin queries for anything
/// richer, and per-user fields never apply to a scan.
fn scan_wire_item(
    item: &ferrofin_traits::providers::DynamicMetadataLookup,
) -> bindings::types::ItemSummary {
    let mut provider_ids = item.provider_ids.clone();
    provider_ids.sort();
    bindings::types::ItemSummary {
        id: item.item_id.to_string(),
        name: item.name.clone(),
        kind: item.kind.clone(),
        path: item.path.clone(),
        parent_id: None,
        run_time_ticks: None,
        genres: Vec::new(),
        premiere_date: None,
        date_created: None,
        community_rating: None,
        production_year: item.production_year,
        is_folder: false,
        played: None,
        is_favorite: None,
        playback_position_ticks: None,
        play_count: None,
        last_played_date: None,
        likes: None,
        artists: Vec::new(),
        album_artists: Vec::new(),
        album: None,
        index_number: item.index_number,
        index_number_end: item.index_number_end,
        parent_index_number: item.parent_index_number,
        tags: Vec::new(),
        provider_ids,
        media_type: None,
        overview: None,
        tagline: None,
        official_rating: None,
        critic_rating: None,
        original_title: None,
        sort_name: None,
        studios: Vec::new(),
        series_id: None,
        series_name: None,
        season_id: None,
        season_name: None,
        episode_title: None,
        is_missing: false,
    }
}

/// What `metadata-lookup` and `remote-images` are asked about `item`.
fn metadata_request(
    item: &ferrofin_traits::providers::DynamicMetadataLookup,
) -> bindings::types::MetadataRequest {
    bindings::types::MetadataRequest {
        item: scan_wire_item(item),
        language: item.language.to_lowercase(),
        country: item.country.to_uppercase(),
        series_provider_ids: item.series_provider_ids.clone(),
    }
}

#[async_trait]
impl ferrofin_traits::providers::DynamicMetadataProvider for WasmMetadataProvider {
    fn name(&self) -> &str {
        // The ADVERTISED identity: a declared provider-descriptor name is
        // what the library-options UI lists and what saved TypeOptions
        // reference — the gate must match on the same string.
        self.plugin
            .provider_info
            .as_ref()
            .map_or(&self.plugin.descriptor.name, |info| &info.name)
    }

    fn library_gated(&self) -> bool {
        // Declaring provider-info opts the plugin into per-library admin
        // control (its checkbox and its rank in the fetcher order); a
        // plugin without one runs ungated and unranked.
        self.plugin.provider_info.is_some()
    }

    /// Read without the scan's gate cache, so the lists follow a toggle at
    /// once.
    async fn is_enabled(&self) -> bool {
        let Some(cx) = self.collaborators.get() else {
            return false;
        };
        matches!(
            cx.plugins.get_plugin(self.plugin.descriptor.id).await,
            Ok(Some(plugin)) if plugin.enabled
        )
    }

    async fn lookup(
        &self,
        item: &ferrofin_traits::providers::DynamicMetadataLookup,
    ) -> Result<Option<ferrofin_traits::providers::DynamicMetadataResult>, ServiceError> {
        // Inert until the composition root arms the collaborators (a scan
        // cannot run before that) and while the plugin is disabled.
        let Some(config) = self.gate().await? else {
            return Ok(None);
        };
        let offer = self
            .plugin
            .runtime
            .metadata_lookup(metadata_request(item), config)
            .await
            .map_err(ServiceError::backend)?;
        let dropped = |field, why: &str| self.drop_value(Some(&display(item.item_id)), field, why);
        Ok(of_storable_size(offer, dropped)
            .map(|found| answered(found, |host| self.may_name_host(host), dropped)))
    }

    fn image_types(&self, kind: &str) -> &[ImageType] {
        let serves = self
            .plugin
            .provider_info
            .as_ref()
            .is_some_and(|info| info.supported_kinds.iter().any(|k| k == kind));
        if serves {
            &self.plugin.image_types
        } else {
            &[]
        }
    }

    async fn images(
        &self,
        item: &ferrofin_traits::providers::DynamicMetadataLookup,
    ) -> Result<Vec<ferrofin_model::providers::RemoteImageInfo>, ServiceError> {
        let Some(config) = self.gate().await? else {
            return Ok(Vec::new());
        };
        let offered = self
            .plugin
            .runtime
            .remote_images(metadata_request(item), config)
            .await
            .map_err(ServiceError::backend)?;
        Ok(offered_images(
            offered,
            &self.plugin.image_types,
            &item.language,
            |host| self.may_name_host(host),
            |field, why| self.drop_value(Some(&display(item.item_id)), field, why),
        ))
    }

    fn answer_limit(&self) -> std::time::Duration {
        self.plugin.runtime.call_limit()
    }

    async fn download_image(&self, url: &str) -> Result<Option<Vec<u8>>, ServiceError> {
        let plugin = Arc::clone(&self.plugin);
        let (cap, timeout) = (self.image_download_cap, self.image_download_timeout);
        let from = ferrofin_util::source_url::redact_url(url);
        let url = url.to_owned();
        tokio::task::spawn_blocking(move || {
            capabilities::download_image(
                &plugin.http,
                &plugin.descriptor.name,
                plugin.private_http_allowed,
                &plugin.egress,
                cap,
                timeout,
                &url,
            )
        })
        .await
        .map_err(|e| ServiceError::backend(format!("image download task failed: {e}")))?
        .or_else(|error| {
            let item_id = ferrofin_providers::rate_limit::request_item();
            let drop = |field, why: &str| {
                self.drop_value(item_id.as_ref(), field, &format!("{from}: {why}"));
            };
            match error {
                capabilities::FetchError::Refused(why) => drop("refused image address", &why),
                capabilities::FetchError::TooLarge(cap) => drop(
                    "image size",
                    &format!("over FERROFIN_WASM_IMAGE_DOWNLOAD_MB ({cap} bytes)"),
                ),
                capabilities::FetchError::Failed(why) => {
                    drop("image download", &why);
                    return Err(ServiceError::backend(why));
                }
            }
            Ok(None)
        })
    }
}

#[async_trait]
impl ferrofin_providers::RemoteSearchProvider for WasmMetadataProvider {
    fn name(&self) -> &str {
        ferrofin_traits::providers::DynamicMetadataProvider::name(self)
    }

    fn supports(&self, item_kind: ferrofin_model::data::BaseItemKind) -> bool {
        self.serves(item_kind)
    }

    /// The plugin reads the library in this call as in the background, for
    /// nobody, so what it finds is not held to what a user may see.
    fn administrators_only(&self) -> bool {
        true
    }

    async fn get_search_results(
        &self,
        request: &ferrofin_traits::providers::RemoteSearchRequest,
    ) -> Result<Vec<ferrofin_model::providers::RemoteSearchResult>, ServiceError> {
        let Some(config) = self.gate().await? else {
            return Ok(Vec::new());
        };
        let info = &request.search_info;
        let mut provider_ids: Vec<_> = info
            .provider_ids
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect();
        provider_ids.sort();
        let asked = bindings::types::SearchRequest {
            kind: format!("{:?}", request.item_kind),
            name: info.name.clone().unwrap_or_default(),
            production_year: info.year,
            language: info
                .metadata_language
                .as_deref()
                .unwrap_or_default()
                .to_lowercase(),
            country: info
                .metadata_country_code
                .as_deref()
                .unwrap_or_default()
                .to_uppercase(),
            index_number: info.index_number,
            parent_index_number: info.parent_index_number,
            provider_ids,
        };
        let found = self
            .plugin
            .runtime
            .remote_search(asked, config)
            .await
            .map_err(ServiceError::backend)?;
        Ok(search_results(
            found,
            |host| self.may_name_host(host),
            |field, why| self.drop_value(Some(&display(request.item_id)), field, why),
        ))
    }
}

/// The [`ScheduledTask`] adapter for one advertised guest task.
/// Caps on declared web transforms — hardcoded abuse guards (a transform
/// is a script/style injection snippet, not a payload channel).
const MAX_TRANSFORMS_PER_PLUGIN: usize = 16;
/// Max bytes for one transform's search or replace text.
const MAX_TRANSFORM_TEXT: usize = 256 * 1024;

/// A declared literal search/replace applied to served `/web` files while
/// its plugin is enabled.
struct LiteralTransform {
    plugin: Uuid,
    plugins: Arc<dyn PluginManager>,
    search: String,
    replace: String,
    /// Whether the over-the-cap skip was logged (once per transform: it
    /// recurs on every serve of the file).
    warned: AtomicBool,
}

impl LiteralTransform {
    /// Whether its plugin is installed and enabled. Checked per serve, like
    /// the host's other surfaces: Disable or uninstall stops the injection at
    /// once, and Enable starts it.
    async fn enabled(&self) -> bool {
        self.plugins
            .get_plugin(self.plugin)
            .await
            .ok()
            .flatten()
            .is_some_and(|d| d.enabled)
    }
}

#[async_trait]
impl ferrofin_traits::plugins::FileTransformer for LiteralTransform {
    async fn transform(&self, path: &str, contents: &str) -> Option<String> {
        if !self.enabled().await {
            return None;
        }
        // Output is bounded, not just input: a common `search` with a large
        // `replace` multiplies the file, recomputed on every anonymous /web
        // GET. One step may add at most one full-size `replace`, so chained
        // steps grow the file linearly, never compounding.
        let growth = self.replace.len().saturating_sub(self.search.len());
        if growth > 0
            && contents
                .matches(self.search.as_str())
                .count()
                .saturating_mul(growth)
                > MAX_TRANSFORM_TEXT
        {
            if !self.warned.swap(true, Ordering::Relaxed) {
                warn!(
                    plugin = %self.plugin,
                    path,
                    max_growth = MAX_TRANSFORM_TEXT,
                    "wasm plugin web transform would grow the file past the cap; \
                     serving it unchanged"
                );
            }
            return None;
        }
        Some(contents.replace(&self.search, &self.replace))
    }

    /// A disabled or uninstalled plugin's transform changes nothing, so the
    /// files it matches are served from disk instead of the pipeline.
    async fn would_transform(&self, _path: &str) -> bool {
        self.enabled().await
    }
}

impl WasmPluginHost {
    /// Registers every plugin's declared web transforms into the server's
    /// transformation pipeline (capped; see the WIT trust note — this is
    /// client-side script injection, the largest grant a plugin has). Each
    /// one applies only while its plugin is enabled, checked per serve, so
    /// Disable, Enable and uninstall take effect without a restart.
    pub async fn register_web_transforms(
        &self,
        service: &Arc<dyn ferrofin_traits::plugins::FileTransformationService>,
        plugin_manager: &Arc<dyn PluginManager>,
    ) {
        for plugin in &self.plugins {
            if plugin.web_transforms.is_empty() {
                continue;
            }
            for transform in plugin.web_transforms.iter().take(MAX_TRANSFORMS_PER_PLUGIN) {
                if transform.search.len() > MAX_TRANSFORM_TEXT
                    || transform.replace.len() > MAX_TRANSFORM_TEXT
                {
                    warn!(
                        plugin = %plugin.descriptor.id,
                        pattern = transform.path_pattern,
                        "wasm plugin web transform exceeds the size cap; skipping it"
                    );
                    continue;
                }
                // An empty search matches at every char boundary, so the
                // replace would land between every byte (the admin-defined
                // path skips blank text the same way).
                if transform.search.trim().is_empty() {
                    warn!(
                        plugin = %plugin.descriptor.id,
                        pattern = transform.path_pattern,
                        "wasm plugin web transform has a blank search; skipping it"
                    );
                    continue;
                }
                // The pipeline matches an exact path, else a regex. A pattern
                // that is not a valid regex (a glob such as `*.chunk.js`)
                // would match nothing, silently.
                if let Err(e) = regex::Regex::new(&transform.path_pattern) {
                    warn!(
                        plugin = %plugin.descriptor.id,
                        pattern = transform.path_pattern,
                        error = %e,
                        "wasm plugin web transform pattern is not a valid regex; skipping it"
                    );
                    continue;
                }
                info!(
                    plugin = %plugin.descriptor.id,
                    pattern = transform.path_pattern,
                    "registering wasm plugin web transform"
                );
                service
                    .add_transformation(
                        plugin.descriptor.id,
                        &transform.path_pattern,
                        Arc::new(LiteralTransform {
                            plugin: plugin.descriptor.id,
                            plugins: Arc::clone(plugin_manager),
                            search: transform.search.clone(),
                            replace: transform.replace.clone(),
                            warned: AtomicBool::new(false),
                        }),
                    )
                    .await;
            }
            if plugin.web_transforms.len() > MAX_TRANSFORMS_PER_PLUGIN {
                warn!(
                    plugin = %plugin.descriptor.id,
                    declared = plugin.web_transforms.len(),
                    "wasm plugin declared more than the transform cap; extras skipped"
                );
            }
        }
    }
}

/// The enabled-gate + config + parsed scan-target kinds for one analyzer's
/// pass; `None` = skip this plugin (disabled, or no parseable targets).
async fn plugin_pass_prelude(
    plugin_manager: &Arc<dyn PluginManager>,
    plugin: &LoadedPlugin,
) -> Result<Option<(String, Vec<ferrofin_model::data::BaseItemKind>)>, ServiceError> {
    let enabled = plugin_manager
        .get_plugin(plugin.descriptor.id)
        .await?
        .is_some_and(|d| d.enabled);
    if !enabled {
        return Ok(None);
    }
    let config = plugin_manager
        .get_plugin_configuration(plugin.descriptor.id)
        .await
        .map_or_else(
            |_| String::from("{}"),
            |bytes| String::from_utf8_lossy(&bytes).into_owned(),
        );
    let kinds: Vec<ferrofin_model::data::BaseItemKind> = plugin
        .scan_targets
        .iter()
        .filter_map(|k| serde_json::from_value(serde_json::Value::String(k.clone())).ok())
        .collect();
    if kinds.is_empty() {
        return Ok(None);
    }
    Ok(Some((config, kinds)))
}

/// The host-reserved state key under which the analysis pass kept its
/// offer-once watermark before `FerrofinPluginOfferedItems` (migration 0049):
/// unix microseconds of the newest DateCreated it had offered. This version
/// only reads it, to switch over ([`WasmMediaAnalysisTask::switch_from_watermark`]),
/// and never writes it, so a previous version still running beside this one
/// (a rolling update) keeps its own place instead of starting from scratch.
const SCAN_WATERMARK_KEY: &str = "host:scan-watermark";

/// The host-reserved state key holding the items the watermark pass had put
/// aside (their library turned the plugin's segments off, or the plugin's
/// segment write was refused) to offer again although the watermark had moved
/// past them. Read only by the switch-over, which leaves them unoffered. Never
/// removed: a previous version running beside this one still reads it.
const SEGMENT_POLICY_PENDING_KEY: &str = "host:segment-policy-pending";

/// The host-reserved state key recording the last [`SCAN_WATERMARK_KEY`]
/// value switched over, so a pass switches each value once: a previous
/// version running beside this one can still move the watermark on.
const SWITCHED_WATERMARK_KEY: &str = "host:scan-watermark-switched";

/// Library items the analysis pass loads per page (the upstream
/// `QueryPageLimit` the library tasks page with). The items a page offered
/// are recorded together, once the page is done.
const ANALYSIS_PAGE_SIZE: usize = 100;

/// The dashboard task driving every analyzer plugin's `scan-media` pass:
/// for each ENABLED plugin with non-empty `scan-targets`, offers each item of
/// those kinds that the plugin has not been offered yet, oldest first and a
/// page at a time. The host records each item it offered to each plugin
/// (`FerrofinPluginOfferedItems`, through the [`PluginOfferedItemStore`]), a
/// page at a time, and the item query leaves out the recorded ones, so an
/// item is offered whatever its DateCreated says. The record is the host's,
/// out of the guest's reach. An item is left unrecorded, and offered on a
/// later pass, while its library turns the plugin's segments off or when the
/// plugin's segment write for it was refused (`policy_skipped`). An orderly
/// guest error is logged (aggregated per pass) and never retried; TRAPS —
/// not orderly errors — count toward the plugin's breaker, like every other
/// guest call. Once the runtime refuses a call (breaker open, runtime gone),
/// the pass offers nothing more; the plugin is skipped until the restart,
/// whose first pass offers the items this one did not reach. A stopped run
/// ends at the item it is on, without waiting for the guest's call, which goes
/// on to its own end: the items offered before it are recorded, it and the
/// later ones are offered on the next run. A server killed partway through a
/// page offers that page's items again. The task itself never fails on a
/// plugin's behavior.
struct WasmMediaAnalysisTask {
    plugins: Vec<Arc<LoadedPlugin>>,
    plugin_manager: Arc<dyn PluginManager>,
    collaborators: Arc<std::sync::OnceLock<capabilities::Collaborators>>,
    offered_items: Arc<dyn PluginOfferedItemStore>,
    state_total_cap: usize,
}

impl WasmMediaAnalysisTask {
    /// The switch from the DateCreated watermark the pass kept before
    /// `FerrofinPluginOfferedItems`: the items it had offered by that rule
    /// (those of `kinds` created at or before the watermark, an undated one
    /// counting as the epoch) are recorded as offered, except the ones it had
    /// put aside, so the switch offers nothing twice.
    ///
    /// A previous version running beside this one (a rolling update) can move
    /// the watermark on, offering what it reached: the next pass switches
    /// again, for the items after the watermark it switched last only, so the
    /// items this version left unrecorded on purpose (their library turns the
    /// plugin's segments off) stay unrecorded.
    ///
    /// `false` when the switch cannot be noted in the plugin's state (full or
    /// unwritable): the pass then offers the plugin nothing, as an item it left
    /// unrecorded on purpose would be recorded by the repeat. `false` too once
    /// the plugin was uninstalled.
    async fn switch_from_watermark(
        &self,
        plugin: &LoadedPlugin,
        kinds: &[ferrofin_model::data::BaseItemKind],
    ) -> Result<bool, ServiceError> {
        let read = |key: &str| -> Option<i64> {
            capabilities::get_state(Some(&plugin.state_path), key)
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .and_then(|text| text.parse().ok())
        };
        let Some(watermark) = read(SCAN_WATERMARK_KEY) else {
            return Ok(true);
        };
        let switched = read(SWITCHED_WATERMARK_KEY);
        if switched.is_some_and(|last| last >= watermark) {
            return Ok(true);
        }
        // A watermark was a DateCreated in whole microseconds, so "at or
        // before it" is "before the next microsecond", and "after it" is
        // "from the next microsecond".
        let after = |micros: i64| chrono::DateTime::from_timestamp_micros(micros.saturating_add(1));
        // Nothing switched yet: no lower bound (`Some(None)`); a last value
        // that is not a time: `None`.
        let created_from = switched.map_or(Some(None), |last| after(last).map(Some));
        let (Some(created_before), Some(created_from)) = (after(watermark), created_from) else {
            warn!(
                plugin = plugin.descriptor.name,
                watermark, "the old analysis watermark is not a time; not switched over"
            );
            return Ok(true);
        };
        let put_aside: Vec<Uuid> =
            capabilities::get_state(Some(&plugin.state_path), SEGMENT_POLICY_PENDING_KEY)
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
        let recorded = self
            .offered_items
            .mark_offered_created_between(
                plugin.descriptor.id,
                kinds,
                created_from,
                created_before,
                // Undated items count as the epoch: at or before the first
                // watermark switched, never after one.
                switched.is_none() && watermark >= 0,
                &put_aside,
            )
            .await?;
        if self.forget_if_uninstalled(plugin.descriptor.id).await? {
            return Ok(false);
        }
        info!(
            plugin = plugin.descriptor.name,
            recorded,
            put_aside = put_aside.len(),
            "analysis offers are now recorded per item: the items up to the old watermark count as offered"
        );
        let noted = capabilities::hold_files(
            self.plugin_manager.as_ref(),
            &plugin.descriptor.id.to_string(),
        )
        .and_then(|_hold| {
            capabilities::set_state_capped(
                Some(&plugin.state_path),
                SWITCHED_WATERMARK_KEY,
                Some(watermark.to_string().into_bytes()),
                self.state_total_cap,
            )
        });
        if let Err(error) = noted {
            warn!(
                plugin = plugin.descriptor.name,
                %error,
                "could not note the analysis watermark switch-over in the plugin's state; the plugin is offered nothing until it can be"
            );
            return Ok(false);
        }
        Ok(true)
    }
}

#[allow(clippy::unnecessary_literal_bound)] // the trait pins `-> &str`
#[async_trait]
impl ScheduledTask for WasmMediaAnalysisTask {
    fn key(&self) -> &str {
        "WasmMediaAnalysis"
    }
    fn name(&self) -> &str {
        "Plugin media analysis"
    }
    fn description(&self) -> &str {
        "Offers new library items to analysis plugins (scan-media)."
    }
    fn category(&self) -> &str {
        "Library"
    }

    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let Some(cx) = self.collaborators.get() else {
            return Err(ServiceError::backend(
                "analysis collaborators are not armed",
            ));
        };
        for plugin in &self.plugins {
            if progress.stop_requested() {
                return Ok(());
            }
            // A dead plugin refuses every offer until the restart: its pass
            // would only re-read the library.
            if plugin.runtime.is_dead() {
                continue;
            }
            let Some((config, kinds)) = plugin_pass_prelude(&self.plugin_manager, plugin).await?
            else {
                continue;
            };
            if !self.switch_from_watermark(plugin, &kinds).await? {
                continue;
            }
            let query = ferrofin_traits::options::InternalItemsQuery {
                include_item_types: kinds,
                // The anti-join: only the items not offered to this plugin
                // yet, so a pass reads what is new, not the whole library.
                not_offered_to_plugin: Some(plugin.descriptor.id),
                order_by: vec![(
                    ferrofin_model::live_tv::ItemSortBy::DateCreated,
                    ferrofin_model::dto::SortOrder::Ascending,
                )],
                ..Default::default()
            };
            // Ids first and rows a page at a time.
            let ids = cx
                .library
                .get_item_ids(&query)
                .await
                .map_err(|e| ServiceError::backend(format!("analysis item query: {e}")))?;
            let outcome = self.offer(cx, plugin, &config, &ids, progress).await?;
            if let Some(error) = &outcome.refused {
                warn!(
                    plugin = plugin.descriptor.name,
                    %error,
                    offered = outcome.offered,
                    "analysis pass stopped: the plugin runtime refused a call; items not reached are offered after the restart"
                );
            }
            if outcome.failed > 0 {
                warn!(
                    plugin = plugin.descriptor.name,
                    failed = outcome.failed,
                    offered = outcome.offered,
                    first = outcome.first_failure.as_deref().unwrap_or(""),
                    "scan-media failures this pass (items offered once; not retried)"
                );
            }
            if outcome.offered > 0 {
                info!(
                    plugin = plugin.descriptor.name,
                    offered = outcome.offered,
                    "analysis pass offered new items"
                );
            }
        }
        Ok(())
    }
}

/// What one plugin's analysis pass did.
#[derive(Default)]
struct OfferOutcome {
    /// Items offered to the guest (its orderly errors included).
    offered: u32,
    /// Offers the guest answered with an orderly error.
    failed: u32,
    /// The first of those, as `item -> error`.
    first_failure: Option<String>,
    /// Why the runtime refused a call, which ended the pass.
    refused: Option<String>,
}

impl WasmMediaAnalysisTask {
    /// Whether the plugin was uninstalled during its pass. The uninstall forgot
    /// the plugin's offers, so the ones the pass has recorded since are
    /// forgotten here: call it after recording.
    async fn forget_if_uninstalled(&self, plugin_id: Uuid) -> Result<bool, ServiceError> {
        if self.plugin_manager.get_plugin(plugin_id).await?.is_some() {
            return Ok(false);
        }
        self.offered_items.forget_plugin(plugin_id).await?;
        Ok(true)
    }

    /// Offers `ids` to `plugin` a page at a time and records the ones it
    /// offered, each page once it is done (or fails partway). Ends with the
    /// page during which the plugin was uninstalled or the run was stopped.
    async fn offer(
        &self,
        cx: &capabilities::Collaborators,
        plugin: &LoadedPlugin,
        config: &str,
        ids: &[Uuid],
        progress: &TaskProgress,
    ) -> Result<OfferOutcome, ServiceError> {
        let mut outcome = OfferOutcome::default();
        for page_ids in ids.chunks(ANALYSIS_PAGE_SIZE) {
            let mut offered = Vec::with_capacity(page_ids.len());
            let stop = progress.cancel_token();
            let page = Self::offer_page(
                cx,
                plugin,
                config,
                page_ids,
                &mut outcome,
                &mut offered,
                stop,
            )
            .await;
            // Recorded even when the page failed or was stopped partway: those
            // items were offered.
            self.offered_items
                .mark_offered(plugin.descriptor.id, &offered)
                .await?;
            let uninstalled = self.forget_if_uninstalled(plugin.descriptor.id).await?;
            page?;
            if progress.stop_requested() || uninstalled || outcome.refused.is_some() {
                break;
            }
        }
        Ok(outcome)
    }

    /// Offers one page of `ids`, oldest first, pushing each item to record
    /// onto `offered`. Stops at the first call the runtime refuses, and once
    /// `stop` is cancelled.
    async fn offer_page(
        cx: &capabilities::Collaborators,
        plugin: &LoadedPlugin,
        config: &str,
        page_ids: &[Uuid],
        outcome: &mut OfferOutcome,
        offered: &mut Vec<Uuid>,
        stop: &ScanCancel,
    ) -> Result<(), ServiceError> {
        let mut page = cx
            .library
            .get_item_list(&ferrofin_traits::options::InternalItemsQuery {
                item_ids: page_ids.to_vec(),
                ..Default::default()
            })
            .await
            .map_err(|e| ServiceError::backend(format!("analysis item page: {e}")))?;
        page.sort_by_key(|entity| entity.date_created);
        let mut external_ids = cx
            .library
            .provider_ids_for_items(page_ids)
            .await
            .map_err(|e| ServiceError::backend(format!("analysis item provider ids: {e}")))?;
        let provider_id = format!("wasm:{}", plugin.descriptor.id);
        for entity in page {
            let item_id = Uuid::parse_str(&entity.id)
                .map_err(|error| ServiceError::backend(error.to_string()))?;
            // Its library turns this plugin's segments off: not offered, and
            // not recorded, so a later pass offers it once allowed.
            if cx
                .media_segments
                .is_registered_segment_provider(&provider_id)
                && !cx
                    .media_segments
                    .is_provider_enabled(item_id, &plugin.descriptor.name)
                    .await?
            {
                continue;
            }
            let external_ids = external_ids.remove(&item_id).unwrap_or_default();
            let item = capabilities::summarize(&entity, None, external_ids);
            let call = plugin.runtime.scan_media(item, config.to_owned());
            let Some(answer) = stop.unless_cancelled(call).await else {
                break;
            };
            match answer {
                Ok(answer) => {
                    // A segment write the host refused leaves the item
                    // unrecorded, to be offered again.
                    if !answer.policy_skipped {
                        offered.push(item_id);
                    }
                    if let Err(e) = answer.result {
                        // Per-item detail stays at debug (volume scales with
                        // library size); one aggregated warn per pass.
                        tracing::debug!(
                            plugin = plugin.descriptor.name,
                            item_id = %entity.id,
                            error = %e,
                            "scan-media failed for one item (offered once; not retried)"
                        );
                        outcome.failed += 1;
                        if outcome.first_failure.is_none() {
                            outcome.first_failure = Some(format!("{} -> {e}", entity.id));
                        }
                    }
                    outcome.offered += 1;
                }
                // The runtime refused the call (breaker open, a lost call,
                // runtime gone):
                // the guest did not analyze it, and nothing after it is
                // offered. Unrecorded, they are offered after the restart.
                Err(error) => {
                    outcome.refused = Some(error);
                    break;
                }
            }
        }
        Ok(())
    }
}

impl WasmPluginHost {
    /// The named-provider identities of every loaded plugin that declares
    /// one — surfaced in the dashboard's library-options fetcher lists.
    #[must_use]
    pub fn provider_names(&self) -> Vec<ferrofin_providers::library_options::PluginFetcher> {
        self.plugins
            .iter()
            .filter_map(|p| {
                let info = p.provider_info.as_ref()?;
                Some(ferrofin_providers::library_options::PluginFetcher {
                    name: info.name.clone(),
                    kinds: info.supported_kinds.clone(),
                    image_types: p.image_types.clone(),
                    subtitles: p.sources.subtitles,
                    lyrics: p.sources.lyrics,
                    similar: p.sources.similar,
                })
            })
            .collect()
    }

    /// The analysis driver task, when any loaded plugin declares
    /// `scan-targets` (`None` otherwise — no task registered, no overhead).
    /// `offered_items` records which items it offered to which plugin.
    #[must_use]
    pub fn analysis_task(
        &self,
        plugin_manager: &Arc<dyn PluginManager>,
        offered_items: Arc<dyn PluginOfferedItemStore>,
    ) -> Option<Arc<dyn ScheduledTask>> {
        let analyzers: Vec<Arc<LoadedPlugin>> = self
            .plugins
            .iter()
            .filter(|p| !p.scan_targets.is_empty())
            .cloned()
            .collect();
        if analyzers.is_empty() {
            return None;
        }
        Some(Arc::new(WasmMediaAnalysisTask {
            plugins: analyzers,
            plugin_manager: Arc::clone(plugin_manager),
            collaborators: Arc::clone(&self.collaborators),
            offered_items,
            state_total_cap: self.settings.state_limit_mb as usize * 1024 * 1024,
        }))
    }
}

/// The `PluginRequestHandler` implementation: routes requests from
/// `/Plugins/{id}/web/…` to the owning plugin's `handle-request` export.
/// Unknown or DISABLED plugins yield `Ok(None)` (the transport 404s) — the
/// kill switch disarms this surface exactly like settings pages.
pub struct WasmRequestDispatcher {
    plugins_by_id: std::collections::HashMap<Uuid, Arc<LoadedPlugin>>,
    plugin_manager: Arc<dyn PluginManager>,
}

impl WasmRequestDispatcher {
    /// Builds the dispatcher over the host's loaded plugins.
    #[must_use]
    pub fn new(host: &WasmPluginHost, plugin_manager: Arc<dyn PluginManager>) -> Self {
        Self {
            plugins_by_id: host
                .plugins()
                .iter()
                .map(|p| (p.descriptor.id, Arc::clone(p)))
                .collect(),
            plugin_manager,
        }
    }
}

#[async_trait]
impl ferrofin_traits::plugins::PluginRequestHandler for WasmRequestDispatcher {
    async fn handle(
        &self,
        plugin_id: Uuid,
        request: ferrofin_traits::plugins::PluginWebRequest,
    ) -> Result<Option<ferrofin_traits::plugins::PluginWebResponse>, ServiceError> {
        let Some(plugin) = self.plugins_by_id.get(&plugin_id) else {
            return Ok(None);
        };
        let enabled = self
            .plugin_manager
            .get_plugin(plugin_id)
            .await?
            .is_some_and(|d| d.enabled);
        if !enabled {
            return Ok(None);
        }
        // Before a slot is taken and before the guest runs.
        let required = plugin.page_rules.required(&request.path);
        if required != PageAccess::Anonymous && !request.is_authenticated {
            return Err(ServiceError::unauthorized("sign in to open this page"));
        }
        if required == PageAccess::Administrator && !request.is_admin {
            return Err(ServiceError::Forbidden(
                "this page is for administrators".to_owned(),
            ));
        }
        let config = self
            .plugin_manager
            .get_plugin_configuration(plugin_id)
            .await
            .map_or_else(
                |_| String::from("{}"),
                |bytes| String::from_utf8_lossy(&bytes).into_owned(),
            );
        let wire = bindings::types::PluginRequest {
            method: request.method,
            path: request.path,
            query: request.query,
            headers: request.headers,
            body: request.body,
            user_id: request.user_id.map(|u| u.to_string()),
            is_admin: request.is_admin,
            is_authenticated: request.is_authenticated,
        };
        let response =
            plugin
                .runtime
                .handle_request(wire, config)
                .await
                .map_err(|err| match err {
                    runtime::RequestError::Busy(why) => ServiceError::unavailable(why),
                    runtime::RequestError::Failed(why) => ServiceError::backend(why),
                })?;
        Ok(Some(ferrofin_traits::plugins::PluginWebResponse {
            status: response.status,
            headers: response.headers,
            body: response.body,
        }))
    }
}

struct WasmTask {
    /// Registry key: `wasm-{plugin-uuid}-{task-id}` (stable across restarts).
    key: String,
    plugin: Arc<LoadedPlugin>,
    task: bindings::types::TaskDescriptor,
    plugin_manager: Arc<dyn PluginManager>,
}

#[async_trait]
impl ScheduledTask for WasmTask {
    fn key(&self) -> &str {
        &self.key
    }

    fn name(&self) -> &str {
        &self.task.name
    }

    fn description(&self) -> &str {
        &self.task.description
    }

    fn category(&self) -> &str {
        &self.task.category
    }

    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // Self-gate on the enabled flag, like every Tier-1a extension task.
        let enabled = self
            .plugin_manager
            .get_plugin(self.plugin.descriptor.id)
            .await?
            .is_some_and(|d| d.enabled);
        if !enabled {
            warn!(
                plugin = self.plugin.descriptor.name,
                task = self.task.name,
                "wasm plugin task skipped: plugin is disabled"
            );
            return Ok(());
        }
        let config = self
            .plugin_manager
            .get_plugin_configuration(self.plugin.descriptor.id)
            .await
            .map_or_else(
                |_| String::from("{}"),
                |bytes| String::from_utf8_lossy(&bytes).into_owned(),
            );

        // The run's one guest call. A stop ends the wait for it: one still
        // queued is then not made, one in progress goes on to its end.
        let call = self.plugin.runtime.run_task(self.task.id.clone(), config);
        let Some(answer) = progress.cancel_token().unless_cancelled(call).await else {
            progress.stopped();
            return Ok(());
        };
        answer.map_err(ServiceError::backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_web_transform_applies_only_while_its_plugin_is_enabled() {
        use ferrofin_traits::plugins::FileTransformer as _;
        let dir = tempfile::tempdir().unwrap();
        let id = descriptor().id;
        let plugins: Arc<dyn PluginManager> =
            Arc::new(ferrofin_core::plugin_manager::FerrofinPluginManager::new(
                vec![ferrofin_core::plugin_manager::RegisteredPlugin::new(
                    descriptor(),
                    None,
                )],
                dir.path().to_path_buf(),
            ));
        let transform = |plugin| LiteralTransform {
            plugin,
            plugins: Arc::clone(&plugins),
            search: "</head>".to_owned(),
            replace: "<script></script></head>".to_owned(),
            warned: AtomicBool::new(false),
        };
        let injected = "<script></script></head>";
        let ours = transform(id);
        assert_eq!(
            ours.transform("index.html", "</head>").await.as_deref(),
            Some(injected)
        );
        assert!(ours.would_transform("index.html").await);
        plugins.disable_plugin(id).await.unwrap();
        assert_eq!(
            ours.transform("index.html", "</head>").await,
            None,
            "disabled: served unchanged"
        );
        assert!(
            !ours.would_transform("index.html").await,
            "disabled: the file skips the pipeline"
        );
        plugins.enable_plugin(id).await.unwrap();
        assert_eq!(
            ours.transform("index.html", "</head>").await.as_deref(),
            Some(injected)
        );
        assert!(ours.would_transform("index.html").await);
        let gone = transform(Uuid::from_u128(8));
        assert_eq!(
            gone.transform("index.html", "</head>").await,
            None,
            "uninstalled (unknown to the manager): served unchanged"
        );
        assert!(!gone.would_transform("index.html").await);
    }

    #[tokio::test]
    async fn a_web_transform_that_would_outgrow_the_cap_serves_the_file_unchanged() {
        use ferrofin_traits::plugins::FileTransformer as _;
        let dir = tempfile::tempdir().unwrap();
        let plugins: Arc<dyn PluginManager> =
            Arc::new(ferrofin_core::plugin_manager::FerrofinPluginManager::new(
                vec![ferrofin_core::plugin_manager::RegisteredPlugin::new(
                    descriptor(),
                    None,
                )],
                dir.path().to_path_buf(),
            ));
        let transform = |search: &str, replace: String| LiteralTransform {
            plugin: descriptor().id,
            plugins: Arc::clone(&plugins),
            search: search.to_owned(),
            replace,
            warned: AtomicBool::new(false),
        };
        // A common search amplified by a large replace: 1000 matches × ~1 KiB.
        let file = "<".repeat(1000);
        let amplifier = transform("<", "x".repeat(1024));
        assert_eq!(amplifier.transform("index.html", &file).await, None);
        assert!(
            amplifier.warned.load(Ordering::Relaxed),
            "the skip is logged"
        );
        // One full-size insertion is exactly the cap, and still applies.
        let insert = "y".repeat(MAX_TRANSFORM_TEXT);
        let injector = transform("</head>", format!("{insert}</head>"));
        assert_eq!(
            injector.transform("index.html", "</head>").await,
            Some(format!("{insert}</head>"))
        );
        // Shrinking or same-size rewrites are never capped.
        let shrinker = transform("<", String::new());
        assert_eq!(
            shrinker.transform("index.html", &file).await.as_deref(),
            Some("")
        );
    }

    fn descriptor() -> PluginDescriptor {
        PluginDescriptor {
            id: Uuid::from_u128(7),
            name: "Evil <img src=x onerror=alert(1)> & \"Co\"".to_owned(),
            version: "1.0.0".to_owned(),
            description: "d".to_owned(),
            enabled: true,
            has_image: false,
            can_uninstall: false,
            configuration_file_name: None,
            not_supported: false,
        }
    }

    #[test]
    fn settings_builders_apply_positive_overrides_and_ignore_zero_and_none() {
        // Each `with_*` override takes a positive value, ignores zero (a zero
        // cap would make every op fail — treated as unset), and ignores None.
        let base = WasmSettings::default();
        let tuned = base
            .clone()
            .with_call_grace_secs(Some(20))
            .with_state_limit_mb(Some(64))
            .with_image_download_mb(Some(40))
            .with_image_timeout_secs(Some(60))
            .with_write_content_mb(Some(4))
            .with_subtitle_extract_mb(Some(20));
        assert_eq!(tuned.call_grace_secs, 20);
        assert_eq!(tuned.state_limit_mb, 64);
        assert_eq!(tuned.image_download_mb, 40);
        assert_eq!(tuned.image_timeout_secs, 60);
        assert_eq!(tuned.write_content_mb, 4);
        assert_eq!(tuned.subtitle_extract_mb, 20);

        // Zero and None both fall back to the defaults.
        let untuned = base
            .clone()
            .with_call_grace_secs(Some(0))
            .with_state_limit_mb(Some(0))
            .with_image_download_mb(None)
            .with_image_timeout_secs(Some(0))
            .with_write_content_mb(None)
            .with_subtitle_extract_mb(Some(0));
        assert_eq!(untuned.call_grace_secs, base.call_grace_secs);
        assert_eq!(untuned.state_limit_mb, base.state_limit_mb);
        assert_eq!(untuned.image_download_mb, base.image_download_mb);
        assert_eq!(untuned.image_timeout_secs, base.image_timeout_secs);
        assert_eq!(untuned.write_content_mb, base.write_content_mb);
        assert_eq!(untuned.subtitle_extract_mb, base.subtitle_extract_mb);
    }

    #[test]
    fn provider_name_violation_flags_empty_reserved_and_oversized() {
        use ferrofin_providers::library_options::fetcher_names;
        assert_eq!(provider_name_violation("").as_deref(), Some("is empty"));
        assert!(
            provider_name_violation(fetcher_names::TMDB)
                .unwrap()
                .contains("built-in fetcher")
        );
        // An id a search gives out finds its provider by this name.
        for source in [
            "open subtitles",
            "LrcLib Lyrics",
            "ListenBrainz",
            "Local Genre/Tag",
            // As its folder is called.
            "Local Genre Tag",
        ] {
            assert!(provider_name_violation(source).is_some(), "{source}");
        }
        assert!(
            provider_name_violation(&"x".repeat(PROVIDER_NAME_MAX + 1))
                .unwrap()
                .contains("exceeds")
        );
        for markup in ["<b>Db", "Db\"", "Db>"] {
            let why = provider_name_violation(markup).expect(markup);
            assert!(why.contains("markup"), "{why}");
        }
        // A distinct, right-sized name is accepted.
        assert!(provider_name_violation("Bob's & Ann's Db").is_none());
        assert!(provider_name_violation(&"x".repeat(PROVIDER_NAME_MAX)).is_none());
    }

    #[test]
    fn authored_pages_pass_through_unchanged() {
        let authored = vec![bindings::types::ConfigPage {
            name: "mypage".to_owned(),
            content: b"<div data-role=\"page\">x</div>".to_vec(),
            enable_in_main_menu: true,
        }];
        let pages = config_pages_for(&descriptor(), &authored);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].name, "mypage");
        assert!(pages[0].enable_in_main_menu);
        assert_eq!(pages[0].bytes, authored[0].content);
    }

    #[test]
    fn oversized_pages_are_dropped_and_the_fallback_covers_a_total_loss() {
        let d = descriptor();
        let big = bindings::types::ConfigPage {
            name: "big".to_owned(),
            content: vec![0u8; 4 * 1024 * 1024 + 1],
            enable_in_main_menu: false,
        };
        let small = bindings::types::ConfigPage {
            name: "small".to_owned(),
            content: b"<div data-role=\"page\">ok</div>".to_vec(),
            enable_in_main_menu: false,
        };
        // Mixed: the oversized page is dropped, the small one survives.
        let pages = config_pages_for(&d, &[big.clone(), small]);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].name, "small");
        // All oversized: the synthesized editor takes over.
        let pages = config_pages_for(&d, &[big]);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].name, format!("wasm-settings-{}", d.id));
    }

    #[test]
    fn missing_pages_synthesize_the_json_editor() {
        let d = descriptor();
        let pages = config_pages_for(&d, &[]);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].name, format!("wasm-settings-{}", d.id));
        assert!(!pages[0].enable_in_main_menu);
        let html = String::from_utf8(pages[0].bytes.clone()).unwrap();
        // The canonical jellyfin-web page shape + the save round-trip calls.
        assert!(html.contains("data-role=\"page\""), "{html}");
        assert!(html.contains("ApiClient.getPluginConfiguration"), "{html}");
        assert!(
            html.contains("ApiClient.updatePluginConfiguration"),
            "{html}"
        );
        assert!(html.contains(&d.id.to_string()), "plugin id embedded");
        // Guest-supplied name is escaped for the HTML context.
        assert!(!html.contains("<img"), "unescaped guest name: {html}");
        assert!(html.contains("&lt;img"), "{html}");
        assert!(html.contains("&amp;"), "{html}");
    }

    fn found() -> crate::bindings::types::MetadataResult {
        crate::bindings::types::MetadataResult {
            overview: None,
            production_year: None,
            community_rating: None,
            genres: Vec::new(),
            provider_ids: Vec::new(),
            tagline: None,
            studios: Vec::new(),
            tags: Vec::new(),
            official_rating: None,
            end_date: None,
            name: None,
            original_title: None,
            sort_name: None,
            premiere_date: None,
            critic_rating: None,
            people: Vec::new(),
        }
    }

    /// [`super::answered`] for a plugin that may contact `photos.example`, with
    /// the fields a value was dropped from.
    fn answered(
        found: crate::bindings::types::MetadataResult,
    ) -> (
        ferrofin_traits::providers::DynamicMetadataResult,
        Vec<&'static str>,
    ) {
        let dropped = std::cell::RefCell::new(Vec::new());
        let answer = super::answered(
            found,
            |host| host == "photos.example",
            |field, _| dropped.borrow_mut().push(field),
        );
        (answer, dropped.into_inner())
    }

    #[rstest::rstest]
    #[case("1999-03-30", Some("1999-03-30T00:00:00Z"))]
    #[case(" 1999-03-30 ", Some("1999-03-30T00:00:00Z"))]
    #[case("1999-03-30T22:00:00-04:00", Some("1999-03-31T02:00:00Z"))]
    #[case("1999-02-30", None)]
    #[case("30/03/1999", None)]
    #[case("1999", None)]
    #[case("99-1-2", None)]
    #[case("+20000-01-01", None)]
    #[case("-0044-03-15", None)]
    #[case("0000-01-01", None)]
    #[case("9999-12-31T23:00:00-04:00", None)]
    #[case("0001-01-01", Some("0001-01-01T00:00:00Z"))]
    fn an_answered_date_is_plain_or_rfc_3339(#[case] text: &str, #[case] stored: Option<&str>) {
        let (answer, dropped) = answered(crate::bindings::types::MetadataResult {
            premiere_date: Some(text.to_owned()),
            end_date: Some(text.to_owned()),
            ..found()
        });
        let stored = stored.map(|text| text.parse::<chrono::DateTime<chrono::Utc>>().unwrap());
        assert_eq!((answer.premiere_date, answer.end_date), (stored, stored));
        let expected: &[&str] = match stored {
            Some(_) => &[],
            None => &["premiere-date", "end-date"],
        };
        assert_eq!(dropped, expected);
    }

    /// A date or a photo left blank is one the plugin does not have, not one
    /// it got wrong.
    #[test]
    fn a_blank_value_is_dropped_silently() {
        let (answer, dropped) = answered(crate::bindings::types::MetadataResult {
            premiere_date: Some(String::new()),
            people: vec![credited("A", Some(" "))],
            ..found()
        });
        assert_eq!(answer.premiere_date, None);
        assert_eq!(answer.people[0].image_url, None);
        assert_eq!(dropped, [""; 0]);
    }

    fn credited(name: &str, image_url: Option<&str>) -> crate::bindings::types::CreditedPerson {
        crate::bindings::types::CreditedPerson {
            name: name.to_owned(),
            role: None,
            kind: "Actor".to_owned(),
            provider_ids: Vec::new(),
            image_url: image_url.map(str::to_owned),
        }
    }

    /// The server fetches a photo for the plugin, so only from where the
    /// plugin may fetch itself; a path would be read as a file here. The person
    /// is credited either way.
    #[rstest::rstest]
    #[case("https://photos.example/a.jpg", Some("https://photos.example/a.jpg"))]
    #[case("HTTP://Photos.Example/a.jpg", Some("http://photos.example/a.jpg"))]
    #[case("https://elsewhere.example/a.jpg", None)]
    #[case("https://photos.example@elsewhere.example/a.jpg", None)]
    #[case("http://127.0.0.1/a.jpg", None)]
    #[case("file://photos.example/etc/passwd", None)]
    #[case("/etc/passwd", None)]
    #[case("photos.example/a.jpg", None)]
    fn a_photo_comes_from_a_host_the_plugin_may_contact(
        #[case] url: &str,
        #[case] kept: Option<&str>,
    ) {
        let (answer, dropped) = answered(crate::bindings::types::MetadataResult {
            people: vec![credited("A", Some(url))],
            ..found()
        });
        assert_eq!(answer.people[0].name, "A");
        assert_eq!(answer.people[0].image_url.as_deref(), kept);
        assert_eq!(dropped.len(), usize::from(kept.is_none()));
    }

    fn searched(name: &str, image_url: Option<&str>) -> crate::bindings::types::SearchResult {
        crate::bindings::types::SearchResult {
            name: name.to_owned(),
            production_year: None,
            overview: None,
            premiere_date: None,
            image_url: image_url.map(str::to_owned),
            provider_ids: Vec::new(),
        }
    }

    /// jellyfin-web writes a result's poster into
    /// `style="background-image:url('…')"` and `<img src="…">` as it is, so
    /// nothing in it may end the attribute or the string.
    #[rstest::rstest]
    #[case::plain(
        "https://a.example/p/x.jpg?w=1&h=2",
        Some("https://a.example/p/x.jpg?w=1&h=2")
    )]
    #[case::attribute(
        "https://a.example/x\"onerror=\"alert(1)",
        Some("https://a.example/x%22onerror=%22alert(1)")
    )]
    #[case::css_string(
        "https://a.example/x');position:fixed;y:url('",
        Some("https://a.example/x%27)%3Bposition:fixed%3By:url(%27")
    )]
    #[case::numeric_reference(
        "https://a.example/x?a=&#39;);position:fixed",
        Some("https://a.example/x?a=&")
    )]
    #[case::named_reference(
        "https://a.example/x?a=&apos;)&quot;",
        Some("https://a.example/x?a=&apos%3B)&quot%3B")
    )]
    #[case::escaped_end("https://a.example/x?a\\", Some("https://a.example/x?a%5C"))]
    #[case::host(
        "https://x\"onerror=\"alert(1).a.example/",
        Some("https://x%22onerror=%22alert(1).a.example/")
    )]
    #[case::script("javascript:alert(1)//a.example", None)]
    #[case::inline("data:image/svg+xml,<svg onload=alert(1)>", None)]
    #[case::a_file("file://a.example/etc/passwd", None)]
    #[case::elsewhere("https://b.example/x.jpg", None)]
    fn a_searchs_poster_cannot_leave_its_place_in_the_page(
        #[case] url: &str,
        #[case] kept: Option<&str>,
    ) {
        let dropped = std::cell::RefCell::new(Vec::new());
        let results = search_results(
            vec![searched("A", Some(url))],
            |host| host.ends_with("a.example"),
            |field, _| dropped.borrow_mut().push(field),
        );
        assert_eq!(results[0].name.as_deref(), Some("A"));
        assert_eq!(results[0].image_url.as_deref(), kept);
        assert_eq!(dropped.into_inner().len(), usize::from(kept.is_none()));
    }

    #[test]
    fn a_search_gives_at_most_50_titled_results() {
        let search = |results| {
            let dropped = std::cell::RefCell::new(Vec::new());
            let kept = search_results(
                results,
                |_| true,
                |field, _| dropped.borrow_mut().push(field),
            );
            (kept, dropped.into_inner())
        };
        let titled = |n: usize| (0..n).map(|i| searched(&i.to_string(), None)).collect();
        let (kept, dropped) = search(titled(50));
        assert_eq!((kept.len(), dropped.len()), (50, 0));
        let (kept, dropped) = search(titled(51));
        assert_eq!((kept.len(), dropped), (50, vec!["results"]));
        assert_eq!(kept[49].name.as_deref(), Some("49"), "the first 50");

        let mut many = searched("A", None);
        many.provider_ids = (0..51).map(|i| (i.to_string(), "1".to_owned())).collect();
        many.premiere_date = Some("soon".to_owned());
        let (kept, dropped) = search(vec![searched(" \t", None), many]);
        assert_eq!(kept.len(), 1, "a result without a title is left out");
        assert_eq!(kept[0].provider_ids.as_ref().unwrap().len(), 50);
        assert_eq!(kept[0].premiere_date, None);
        assert_eq!(dropped, ["name", "premiere-date"]);
    }

    #[test]
    fn an_offer_gives_at_most_50_images_of_a_type() {
        use crate::bindings::types::ImageCandidate;
        let image = |kind: &str, n: usize| ImageCandidate {
            kind: kind.to_owned(),
            url: format!("https://a.example/{n}"),
            width: Some(u32::MAX),
            height: None,
            language: None,
        };
        let dropped = std::cell::RefCell::new(Vec::new());
        let kept = offered_images(
            (0..51)
                .map(|n| image("Logo", n))
                .chain([image("Banner", 51)])
                .collect(),
            &[ImageType::Logo, ImageType::Banner],
            "",
            |_| true,
            |field, _| dropped.borrow_mut().push(field),
        );
        let addresses: Vec<_> = kept.iter().filter_map(|image| image.url.clone()).collect();
        let first_50_and_the_banner: Vec<_> = (0..50)
            .chain([51])
            .map(|n| format!("https://a.example/{n}"))
            .collect();
        assert_eq!(addresses, first_50_and_the_banner);
        assert_eq!(dropped.into_inner(), ["remote-images"]);
        assert_eq!(kept[0].width, None, "wider than any image is not known");
    }

    /// An image in the library's language goes first, then an English one, then
    /// one without a language; within a language the plugin's order stands.
    #[test]
    fn an_offer_goes_by_the_librarys_language() {
        let offered = [Some("de"), None, Some("en"), Some("fr"), Some("FR")]
            .into_iter()
            .enumerate()
            .map(|(n, language)| crate::bindings::types::ImageCandidate {
                kind: "Logo".to_owned(),
                url: format!("https://a.example/{n}"),
                width: None,
                height: None,
                language: language.map(str::to_owned),
            })
            .collect();
        let kept = offered_images(offered, &[ImageType::Logo], "fr", |_| true, |_, _| {});
        let languages: Vec<_> = kept.iter().map(|image| image.language.as_deref()).collect();
        assert_eq!(
            languages,
            [Some("fr"), Some("FR"), Some("en"), None, Some("de")]
        );
    }

    /// jellyfin-web's image dialog puts an image's language into the page as
    /// it is.
    #[test]
    fn an_offered_language_holds_no_markup() {
        let offered = vec![crate::bindings::types::ImageCandidate {
            kind: "Logo".to_owned(),
            url: "https://a.example/logo.png".to_owned(),
            width: None,
            height: None,
            language: Some("en\"><script>".to_owned()),
        }];
        let dropped = std::cell::RefCell::new(Vec::new());
        let kept = offered_images(
            offered,
            &[ImageType::Logo],
            "",
            |_| true,
            |field, _| dropped.borrow_mut().push(field),
        );
        assert_eq!(kept[0].language, None);
        assert_eq!(dropped.into_inner(), ["language"]);
    }

    #[test]
    fn an_answer_over_1_mib_of_text_is_not_used() {
        const PART: usize = MAX_ANSWERED_TEXT / 16;
        let text = |len: usize| "x".repeat(len - 1);
        // 16 texts, one of each kind: the limit, and `last` more bytes.
        let answer = |last: usize| crate::bindings::types::MetadataResult {
            name: Some(text(PART)),
            original_title: Some(text(PART)),
            sort_name: Some(text(PART)),
            overview: Some(text(PART)),
            tagline: Some(text(PART)),
            official_rating: Some(text(PART)),
            genres: vec![text(PART)],
            studios: vec![text(PART)],
            tags: vec![text(PART)],
            provider_ids: vec![(text(PART), text(PART))],
            people: vec![crate::bindings::types::CreditedPerson {
                role: Some(text(PART)),
                kind: text(PART),
                provider_ids: vec![(text(PART), text(PART + last))],
                ..credited(&text(PART), None)
            }],
            ..found()
        };
        let dropped = std::cell::RefCell::new(Vec::new());
        let used = |offer| {
            super::of_storable_size(offer, |field, _| dropped.borrow_mut().push(field)).is_some()
        };
        assert!(used(Some(answer(0))));
        assert!(!used(None));
        assert!(dropped.borrow().is_empty());
        assert!(!used(Some(answer(1))));
        assert!(!used(Some(crate::bindings::types::MetadataResult {
            tags: vec![String::new(); MAX_ANSWERED_TEXT + 1],
            ..found()
        })));
        assert_eq!(dropped.into_inner(), ["answer", "answer"]);
    }

    #[test]
    fn an_answer_credits_at_most_200_people() {
        let people = |n: usize| crate::bindings::types::MetadataResult {
            people: (0..n).map(|i| credited(&i.to_string(), None)).collect(),
            ..found()
        };
        let (answer, dropped) = answered(people(200));
        assert_eq!((answer.people.len(), dropped.len()), (200, 0));
        let (answer, dropped) = answered(people(201));
        assert_eq!((answer.people.len(), dropped), (200, vec!["people"]));
        assert_eq!(answer.people[199].name, "199", "the first 200");

        let mut person = credited("A", None);
        person.provider_ids = (0..51).map(|i| (i.to_string(), "1".to_owned())).collect();
        let (answer, _) = answered(crate::bindings::types::MetadataResult {
            people: vec![person],
            ..found()
        });
        assert_eq!(answer.people[0].provider_ids.len(), 50);
    }

    #[test]
    fn a_scanned_item_is_offered_its_ids_sorted_by_provider() {
        let known = |provider: &str| (provider.to_owned(), "1".to_owned());
        let item = super::scan_wire_item(&ferrofin_traits::providers::DynamicMetadataLookup {
            provider_ids: vec![known("Tmdb"), known("Imdb")],
            ..Default::default()
        });
        assert_eq!(item.provider_ids, [known("Imdb"), known("Tmdb")]);
    }
}
