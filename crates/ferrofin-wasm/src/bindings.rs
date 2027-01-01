//! Generated component-model bindings for the newest `ferrofin:plugin` world,
//! plus the host-side state each plugin [`Store`](wasmtime::Store) carries.
//! Plugins built for an older supported version go through its adapter
//! ([`v0_5`]).
//!
//! The [`bindgen!`](wasmtime::component::bindgen) macro turns
//! `wit/ferrofin-plugin.wit` into typed Rust: the [`Plugin`] world struct
//! (typed wrappers over the guest's exports) and the
//! `host::Host` trait this module implements
//! for [`HostState`]. Synchronous bindings are deliberate: every guest call
//! already runs on the plugin's dedicated runtime thread (see
//! [`runtime`](crate::runtime)), so async plumbing here would buy nothing.

use tracing::{debug, error, info, trace, warn};
use wasmtime::StoreLimits;
use wasmtime::component::bindgen;
use wasmtime_wasi::p2::bindings::clocks::monotonic_clock;

/// The bindgen output — a generated module tree we cannot document item-by-
/// item, hence the lint carve-outs (the WIT file carries the real docs).
#[allow(missing_docs, clippy::pedantic, clippy::all)]
mod generated {
    use super::bindgen;
    bindgen!({
        path: "wit",
        world: "plugin",
    });
}

pub mod v0_5;

pub use generated::ferrofin::plugin::host;
pub use generated::ferrofin::plugin::types;
pub use generated::{Plugin, PluginPre};

/// The per-plugin data behind each `Store<HostState>`: the identity used to
/// tag log lines, the latest configuration snapshot, the resource limits
/// wasmtime enforces on the guest's linear memory, and a **locked-down**
/// WASI context.
///
/// The WASI context exists only so guests written against `std` (the
/// `wasm32-wasip2` target) can link their runtime imports — it grants
/// nothing: no preopened directories (⇒ no filesystem), no socket
/// capability (⇒ no network), no environment, no CLI args, null stdio. The
/// only real capabilities remain the `ferrofin:plugin/host` functions.
pub struct HostState {
    /// The plugin's display name, prefixed onto every guest log line.
    pub plugin_name: String,
    /// The plugin's stable id, tagged onto every guest log line.
    pub plugin_id: String,
    /// The most recent persisted configuration JSON, refreshed by the runtime
    /// before each guest call so `get-config` never needs an async hop.
    pub config_json: String,
    /// The memory ceiling handed to [`wasmtime::Store::limiter`].
    pub limits: StoreLimits,
    /// The memory ceiling in bytes — also caps `http-fetch` response bodies
    /// (a body that can't fit in guest memory is refused before the host
    /// buffers it).
    pub memory_limit_bytes: usize,
    /// The blocking HTTP clients behind `http-fetch`, with the call timeout
    /// and the private destinations listed for this plugin baked in at
    /// construction.
    pub http: std::sync::Arc<crate::capabilities::GuestHttp>,
    /// The per-call timeout (the shared clients' is not readable). A fetch
    /// gets the smaller of it and the time left in the call
    /// ([`fetch_timeout`]).
    pub http_timeout: std::time::Duration,
    /// The operator-configured total state cap, in bytes
    /// (`FERROFIN_WASM_STATE_LIMIT_MB`, default 8 MiB).
    pub state_total_cap: usize,
    /// The operator-configured cap on one `write-lyrics`/`write-subtitles`
    /// payload, in bytes (`FERROFIN_WASM_WRITE_CONTENT_MB`, default 2 MiB).
    pub write_content_cap: usize,
    /// The operator-configured cap on one extracted subtitle track, in
    /// bytes (`FERROFIN_WASM_SUBTITLE_EXTRACT_MB`, default 10 MiB).
    pub subtitle_extract_cap: usize,
    /// Where this plugin's key/value state persists
    /// (`{plugins_dir}/{id}.state.json`). `None` until the plugin's id is
    /// known (during the identity calls at load) and in throwaway
    /// validation stores — state ops fail cleanly there.
    pub state_path: Option<std::path::PathBuf>,
    /// Whether THIS plugin may reach every private/loopback destination
    /// (`FERROFIN_WASM_PRIVATE_HTTP_ALLOW` holds its id alone, or `*`). The
    /// ones listed for it are in `http`.
    pub private_http_allowed: bool,
    /// The plugin's declared public-egress allowlist (deny-by-default).
    pub egress: std::sync::Arc<crate::capabilities::EgressPolicy>,
    /// The manager handles behind `query-items`/`write-media-segments`,
    /// installed by the composition root after loading (empty during load).
    pub collaborators: std::sync::Arc<std::sync::OnceLock<crate::capabilities::Collaborators>>,
    /// True when this guest call attempted a write suppressed by live segment policy.
    pub segment_policy_skipped: bool,
    /// The `set-user-data` writes this guest call made, which
    /// [`HostState::log_user_data_writes`] logs once it returns.
    pub user_data_writes: usize,
    /// When the current guest call's time budget runs out, armed with the
    /// epoch deadline (`InstanceSpec::arm_deadline`). Epoch checks only run
    /// in wasm code, so WASI clock waits ([`DeadlineClocks`]) and the bounded
    /// host waits are capped at this instead.
    pub call_deadline: std::time::Instant,
    /// Who the current guest call acts for, which bounds what it may read and
    /// write ([`HostState::access`]).
    pub caller: crate::access::Caller,
    /// The access the plugin declared, or that was worked out for one built
    /// before plugins declared it. Empty during load.
    pub groups: crate::access::Groups,
    /// What the plugin did lately that is limited, in this instance and before.
    pub rates: std::sync::Arc<crate::rates::Rates>,
    /// The empty WASI context (see the struct docs).
    pub wasi: wasmtime_wasi::WasiCtx,
    /// The resource table WASI's generated bindings require.
    pub table: wasmtime::component::ResourceTable,
}

impl HostState {
    /// Logs at info how many user-data writes the guest call that just
    /// returned made, naming the plugin, and starts the count again. Each
    /// write is logged at debug, as a sync plugin may write one per item in
    /// the library (LOGGING.md rule 1).
    pub fn log_user_data_writes(&mut self) {
        let writes = std::mem::take(&mut self.user_data_writes);
        if writes > 0 {
            tracing::info!(
                plugin = self.plugin_name,
                writes,
                "wasm plugin wrote user data"
            );
        }
    }

    /// The locked-down WASI context every plugin store gets: nothing
    /// attached, nothing inherited.
    ///
    /// Keep it that way: with no preopens, sockets or real stdio, the
    /// `monotonic-clock` subscribes are the only waits a guest can reach, so
    /// [`DeadlineClocks`] alone holds them to the call deadline. Granting any
    /// I/O here adds pollables that can block past it.
    #[must_use]
    pub fn empty_wasi() -> wasmtime_wasi::WasiCtx {
        wasmtime_wasi::WasiCtxBuilder::new().build()
    }
}

impl HostState {
    /// The plugin's own lists and tags, as a call with `access` may change them.
    fn own<'a>(&'a self, access: crate::access::Access<'a>) -> crate::own_lists::Own<'a> {
        crate::own_lists::Own {
            access,
            plugin_id: &self.plugin_id,
            state_path: self.state_path.as_deref(),
            state_cap: self.state_total_cap,
        }
    }
}

impl wasmtime_wasi::WasiView for HostState {
    fn ctx(&mut self) -> wasmtime_wasi::WasiCtxView<'_> {
        wasmtime_wasi::WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// `wasi:clocks/monotonic-clock` with every wait held to the guest call's
/// deadline. Linked over wasmtime-wasi's own (which `subscribe`s for any
/// duration, and waits forever on one it cannot represent): a guest blocked
/// in `pollable.block`/`poll` is in host code, where the epoch deadline
/// never fires. A wait is cut to the time left; once none is left, the
/// subscribe traps, as the epoch would. That covers every wait only while
/// the ctx grants no I/O ([`HostState::empty_wasi`]).
pub struct DeadlineClocks;

impl wasmtime::component::HasData for DeadlineClocks {
    type Data<'a> = DeadlineClocksView<'a>;
}

impl DeadlineClocks {
    /// The linker getter: the store's WASI clocks plus its call deadline.
    pub fn view(state: &mut HostState) -> DeadlineClocksView<'_> {
        let deadline = state.call_deadline;
        DeadlineClocksView {
            clocks: wasmtime_wasi::clocks::WasiClocksView::clocks(state),
            deadline,
        }
    }
}

/// What [`DeadlineClocks`] hands each `monotonic-clock` call.
pub struct DeadlineClocksView<'a> {
    clocks: wasmtime_wasi::clocks::WasiClocksCtxView<'a>,
    deadline: std::time::Instant,
}

impl DeadlineClocksView<'_> {
    /// Nanoseconds left in the call's budget, or the trap once it is spent.
    fn remaining_nanos(&self) -> wasmtime::Result<u64> {
        let left = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(wasmtime::Error::msg(
                "plugin call deadline exceeded while waiting on wasi:clocks",
            ));
        }
        Ok(u64::try_from(left.as_nanos()).unwrap_or(u64::MAX))
    }
}

impl monotonic_clock::Host for DeadlineClocksView<'_> {
    fn now(&mut self) -> wasmtime::Result<monotonic_clock::Instant> {
        monotonic_clock::Host::now(&mut self.clocks)
    }

    fn resolution(&mut self) -> wasmtime::Result<monotonic_clock::Duration> {
        monotonic_clock::Host::resolution(&mut self.clocks)
    }

    fn subscribe_instant(
        &mut self,
        when: monotonic_clock::Instant,
    ) -> wasmtime::Result<wasmtime::component::Resource<wasmtime_wasi::p2::DynPollable>> {
        let latest =
            monotonic_clock::Host::now(&mut self.clocks)?.saturating_add(self.remaining_nanos()?);
        monotonic_clock::Host::subscribe_instant(&mut self.clocks, when.min(latest))
    }

    fn subscribe_duration(
        &mut self,
        when: monotonic_clock::Duration,
    ) -> wasmtime::Result<wasmtime::component::Resource<wasmtime_wasi::p2::DynPollable>> {
        let left = self.remaining_nanos()?;
        monotonic_clock::Host::subscribe_duration(&mut self.clocks, when.min(left))
    }
}

// The `types` interface carries only type definitions; its generated host
// trait is empty but must still be implemented for the linker bound.
impl types::Host for HostState {}

/// The most of one guest log message written to the log, in bytes of the
/// guest's text; the rest is cut (on a character boundary) and the cut noted,
/// so one call cannot write megabytes into the log. The bound is on the input:
/// escaping control characters can lengthen the logged line (`\u{1}` is six
/// bytes). Candidate server setting; it ships as this constant (owner,
/// 2026-10-24).
const MAX_GUEST_LOG_MESSAGE_BYTES: usize = 8 * 1024;

/// `message` as the log records it: whole when it fits in
/// [`MAX_GUEST_LOG_MESSAGE_BYTES`], else its head and how long it was.
pub(crate) fn guest_log_text(message: &str) -> std::borrow::Cow<'_, str> {
    if message.len() <= MAX_GUEST_LOG_MESSAGE_BYTES {
        return std::borrow::Cow::Borrowed(message);
    }
    let mut end = MAX_GUEST_LOG_MESSAGE_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    std::borrow::Cow::Owned(format!(
        "{}… ({} bytes, truncated)",
        &message[..end],
        message.len()
    ))
}

/// The timeout one `http-fetch` gets: the call timeout, cut to the time left
/// before the guest call's `deadline` — a fetch that ran on would only see
/// the guest trap at its deadline the moment the response came back.
///
/// # Errors
/// [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME) when no time is left.
pub fn fetch_timeout(
    call_timeout: std::time::Duration,
    deadline: std::time::Instant,
) -> Result<std::time::Duration, String> {
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    if left.is_zero() {
        return Err(crate::capabilities::OUT_OF_TIME.to_owned());
    }
    Ok(call_timeout.min(left))
}

impl host::Host for HostState {
    fn log(&mut self, level: types::LogLevel, message: String) {
        // Guest text is data, not format. It is a field of its own: named
        // `message`, it would be the event's message, which the text log
        // writes raw (so a line break forged a line in the file behind
        // `/System/Logs`) and which replaces the static text in JSON. Debug
        // formatting quotes it and escapes line breaks, carriage returns and
        // escape sequences.
        let plugin = self.plugin_name.as_str();
        let plugin_id = self.plugin_id.as_str();
        let guest_message = guest_log_text(&message);
        match level {
            types::LogLevel::Trace => {
                trace!(plugin, plugin_id, ?guest_message, "wasm plugin log");
            }
            types::LogLevel::Debug => {
                debug!(plugin, plugin_id, ?guest_message, "wasm plugin log");
            }
            types::LogLevel::Info => info!(plugin, plugin_id, ?guest_message, "wasm plugin log"),
            types::LogLevel::Warn => warn!(plugin, plugin_id, ?guest_message, "wasm plugin log"),
            types::LogLevel::Error => {
                error!(plugin, plugin_id, ?guest_message, "wasm plugin log");
            }
        }
    }

    fn get_config(&mut self) -> String {
        self.config_json.clone()
    }

    fn http_fetch(&mut self, request: types::HttpRequest) -> Result<types::HttpResponse, String> {
        // Same load-time gate as query-items/write-media-segments: the
        // collaborators cell is armed only after ALL plugins have loaded, so
        // an unarmed cell means we are inside a `descriptor`/`default-config`/
        // `tasks` call. Those metadata exports run at boot even for a plugin
        // the admin disabled (they must, to appear in `/Plugins`), and
        // http-fetch is the one capability with outbound reach — deny it there
        // so "disabled" (and load itself) can never phone home.
        if self.collaborators.get().is_none() {
            return Err("http-fetch is not available during plugin load".to_owned());
        }
        crate::capabilities::http_fetch(
            &self.http,
            &self.plugin_name,
            self.memory_limit_bytes,
            self.private_http_allowed,
            &self.egress,
            fetch_timeout(self.http_timeout, self.call_deadline)?,
            &request,
        )
    }

    fn get_state(&mut self, key: String) -> Option<Vec<u8>> {
        // `host:`-prefixed keys are the HOST'S bookkeeping (e.g. the
        // analysis pass's switch-over from its old watermark) — invisible
        // and unwritable from the guest, or a plugin could steer which items
        // the host counts as offered to it.
        if key.starts_with("host:") {
            return None;
        }
        crate::capabilities::get_state(self.state_path.as_deref(), &key)
    }

    fn set_state(&mut self, key: String, value: Option<Vec<u8>>) -> Result<(), String> {
        if key.starts_with("host:") {
            return Err("keys prefixed `host:` are reserved for the server".to_owned());
        }
        // Unarmed while the plugin loads, before anything can uninstall it.
        let _hold = match self.collaborators.get() {
            Some(cx) => Some(crate::capabilities::hold_files(
                cx.plugins.as_ref(),
                &self.plugin_id,
            )?),
            None => None,
        };
        crate::capabilities::set_state_capped(
            self.state_path.as_deref(),
            &key,
            value,
            self.state_total_cap,
        )
    }

    fn next_up(&mut self, user_id: String, limit: u32) -> Result<Vec<types::ItemSummary>, String> {
        let access = self.access("next-up")?;
        access.check_user(&user_id)?;
        crate::capabilities::next_up(access.cx, self.call_deadline, &user_id, limit)
    }

    fn set_user_data(
        &mut self,
        user_id: String,
        item_id: String,
        update: types::UserDataUpdate,
    ) -> Result<(), String> {
        let access = self.access("set-user-data")?;
        access.check_user(&user_id)?;
        let user = crate::capabilities::parse_uuid("user-id", &user_id)?;
        // A task's or an administrator's write too: nobody has a watch state
        // for what they cannot open.
        access.check_items_of(user, std::slice::from_ref(&item_id))?;
        crate::capabilities::set_user_data(
            access.cx,
            &self.plugin_name,
            &user_id,
            &item_id,
            &update,
        )?;
        self.user_data_writes += 1;
        Ok(())
    }

    fn send_message(
        &mut self,
        target: types::MessageTarget,
        title: String,
        text: String,
        seconds: u32,
    ) -> Result<u32, String> {
        let access = self.access("send-message")?;
        let to = match target {
            types::MessageTarget::User(named) => {
                access.check_user(&named)?;
                Some(crate::capabilities::parse_uuid("user-id", &named)?)
            }
            types::MessageTarget::NowPlaying if access.own_user().is_some() => {
                return Err("a web request sends only to the user who made it".to_owned());
            }
            types::MessageTarget::NowPlaying => None,
        };
        crate::messages::send(
            access.cx,
            self.call_deadline,
            &self.rates,
            &self.plugin_name,
            to,
            (&title, &text, seconds),
        )
    }

    fn write_lyrics(
        &mut self,
        item_id: String,
        format: String,
        content: Vec<u8>,
    ) -> Result<(), String> {
        let access = self.access("write-lyrics")?;
        access.check_permission("manage lyrics", |p| p.enable_lyric_management)?;
        access.check_items(std::slice::from_ref(&item_id))?;
        crate::capabilities::write_lyrics(
            access.cx,
            self.write_content_cap,
            &item_id,
            &format,
            &content,
        )
    }

    fn write_subtitles(
        &mut self,
        item_id: String,
        language: String,
        format: String,
        content: Vec<u8>,
    ) -> Result<(), String> {
        let access = self.access("write-subtitles")?;
        access.check_permission("manage subtitles", |p| p.enable_subtitle_management)?;
        access.check_items(std::slice::from_ref(&item_id))?;
        crate::capabilities::write_subtitles(
            access.cx,
            self.write_content_cap,
            &item_id,
            &language,
            &format,
            &content,
        )
    }

    fn create_collection(&mut self, name: String, item_ids: Vec<String>) -> Result<String, String> {
        let access = self.access("create-collection")?;
        access.check_permission("manage collections", |p| p.enable_collection_management)?;
        access.check_items(&item_ids)?;
        self.own(access).create_collection(&name, &item_ids)
    }

    fn update_collection(
        &mut self,
        collection_id: String,
        add: Vec<String>,
        remove: Vec<String>,
    ) -> Result<(), String> {
        let access = self.access("update-collection")?;
        access.check_items(&add)?;
        access.check_items(&remove)?;
        self.own(access)
            .update_collection(&collection_id, &add, &remove)
    }

    fn update_own_collection(
        &mut self,
        collection_id: String,
        changes: types::CollectionChanges,
    ) -> Result<(), String> {
        let access = self.access("update-own-collection")?;
        self.own(access)
            .update_own_collection(&collection_id, &changes)
    }

    fn create_playlist(
        &mut self,
        owner_id: String,
        name: String,
        item_ids: Vec<String>,
        public: bool,
    ) -> Result<String, String> {
        let access = self.access("create-playlist")?;
        self.own(access)
            .create_playlist(&owner_id, &name, &item_ids, public)
    }

    fn update_playlist(
        &mut self,
        playlist_id: String,
        name: Option<String>,
        item_ids: Option<Vec<String>>,
    ) -> Result<(), String> {
        let access = self.access("update-playlist")?;
        self.own(access)
            .update_playlist(&playlist_id, name.as_deref(), item_ids.as_deref())
    }

    fn delete_own_list(&mut self, list_id: String) -> Result<(), String> {
        let access = self.access("delete-own-list")?;
        self.own(access).delete_own_list(&list_id)
    }

    fn set_own_tags(&mut self, items: Vec<types::ItemTags>) -> Result<u32, String> {
        let access = self.access("set-own-tags")?;
        self.own(access).set_own_tags(&items)
    }

    fn refresh_item(&mut self, item_id: String) -> Result<(), String> {
        let access = self.access("refresh-item")?;
        access.check_administrator("refresh items")?;
        crate::capabilities::refresh_item(access.cx, self.call_deadline, &self.rates, &item_id)
    }

    fn log_activity(&mut self, name: String, text: String) -> Result<(), String> {
        let access = self.access("log-activity")?;
        access.check_administrator("write to the activity log")?;
        crate::messages::log_activity(
            access.cx,
            self.call_deadline,
            &self.rates,
            &self.plugin_name,
            (&name, &text),
        )
    }

    fn set_item_links(&mut self, links: Vec<types::ItemLink>) -> Result<(), String> {
        let access = self.access("set-item-links")?;
        crate::item_links::set_item_links(
            access.cx,
            &self.plugin_id,
            self.state_path.as_deref(),
            self.state_total_cap,
            links,
        )
    }

    fn set_hidden_details(
        &mut self,
        user_id: String,
        rules: Vec<types::HideRule>,
    ) -> Result<(), String> {
        let access = self.access("set-hidden-details")?;
        access.check_user(&user_id)?;
        crate::hidden_details::set_hidden_details(
            access.cx,
            self.call_deadline,
            &self.plugin_id,
            self.state_path.as_deref(),
            self.state_total_cap,
            &user_id,
            &rules,
        )
    }

    fn set_badges(&mut self, entries: Vec<types::ItemBadges>) -> Result<(), String> {
        let access = self.access("set-badges")?;
        access.check_administrator("change everybody's posters")?;
        crate::badges::set_badges(
            access.cx,
            &self.plugin_id,
            self.state_path.as_deref(),
            self.state_total_cap,
            entries,
        )
    }

    fn extract_subtitle_track(
        &mut self,
        item_id: String,
        stream_index: u32,
    ) -> Result<Vec<u8>, String> {
        let access = self.access("extract-subtitle-track")?;
        access.check_items(std::slice::from_ref(&item_id))?;
        crate::capabilities::extract_subtitle_track(
            access.cx,
            self.call_deadline,
            self.subtitle_extract_cap,
            &item_id,
            stream_index,
        )
    }

    fn item_details(&mut self, ids: Vec<String>) -> Result<Vec<types::ItemDetail>, String> {
        let access = self.access("item-details")?;
        if ids.len() > crate::capabilities::ITEM_DETAILS_MAX {
            return Err(format!(
                "at most {} items per call",
                crate::capabilities::ITEM_DETAILS_MAX
            ));
        }
        access.check_items(&ids)?;
        crate::capabilities::item_details(
            access.cx,
            self.call_deadline,
            access.own_user().as_deref(),
            &ids,
        )
    }

    fn item_segments(&mut self, item_id: String) -> Result<Vec<types::MediaSegment>, String> {
        let view = self
            .access("item-segments")?
            .view(types::ItemScope::Server)?;
        crate::surroundings::item_segments(&view, &item_id)
    }

    fn item_lyrics(&mut self, item_id: String) -> Result<Vec<types::LyricLine>, String> {
        let view = self.access("item-lyrics")?.view(types::ItemScope::Server)?;
        crate::surroundings::item_lyrics(&view, &item_id)
    }

    fn item_containers(
        &mut self,
        item_id: String,
        scope: types::ItemScope,
        start_index: u32,
        limit: u32,
    ) -> Result<types::ItemPage, String> {
        let view = self.access("item-containers")?.view(scope)?;
        crate::surroundings::item_containers(&view, &item_id, start_index, limit)
    }

    fn container_items(
        &mut self,
        container_id: String,
        scope: types::ItemScope,
        start_index: u32,
        limit: u32,
    ) -> Result<types::ItemPage, String> {
        let view = self.access("container-items")?.view(scope)?;
        crate::surroundings::container_items(&view, &container_id, start_index, limit)
    }

    fn similar_items(
        &mut self,
        item_id: String,
        scope: types::ItemScope,
        limit: u32,
    ) -> Result<Vec<types::ItemSummary>, String> {
        let view = self.access("similar-items")?.view(scope)?;
        crate::surroundings::similar_items(&view, &item_id, limit)
    }

    fn libraries(&mut self, scope: types::ItemScope) -> Result<Vec<types::LibraryInfo>, String> {
        let view = self.access("libraries")?.view(scope)?;
        crate::surroundings::libraries(&view)
    }

    fn item_image(
        &mut self,
        item_id: String,
        image_type: String,
        index: u32,
        max_dimension: u32,
    ) -> Result<Vec<u8>, String> {
        let view = self.access("item-image")?.view(types::ItemScope::Server)?;
        crate::surroundings::item_image(&view, &item_id, &image_type, index, max_dimension)
    }

    fn users(&mut self) -> Result<Vec<types::UserInfo>, String> {
        let view = self.access("users")?.view(types::ItemScope::Server)?;
        crate::people::users(&view)
    }

    fn now_playing(&mut self) -> Result<Vec<types::PlayingInfo>, String> {
        let view = self.access("now-playing")?.view(types::ItemScope::Server)?;
        crate::people::now_playing(&view)
    }

    fn caller_limits(&mut self) -> Result<types::UserLimits, String> {
        crate::people::caller_limits(self)
    }

    fn media_info(&mut self, item_id: String) -> Result<types::MediaTechnicalInfo, String> {
        let access = self.access("media-info")?;
        access.check_items(std::slice::from_ref(&item_id))?;
        crate::capabilities::media_info(access.cx, self.call_deadline, &item_id)
    }

    fn extract_audio(&mut self, window: types::AudioWindow) -> Result<types::AudioChunk, String> {
        let access = self.access("extract-audio")?;
        access.check_items(std::slice::from_ref(&window.item_id))?;
        crate::capabilities::extract_audio(
            access.cx,
            self.call_deadline,
            self.memory_limit_bytes,
            &window,
        )
    }

    fn extract_frames(
        &mut self,
        request: types::FrameRequest,
    ) -> Result<Vec<types::VideoFrame>, String> {
        let access = self.access("extract-frames")?;
        access.check_items(std::slice::from_ref(&request.item_id))?;
        crate::capabilities::extract_frames(access.cx, self.call_deadline, &request)
    }

    fn query_items(&mut self, mut query: types::ItemQuery) -> Result<types::ItemPage, String> {
        let access = self.access("query-items")?;
        query.scope = access.scope(query.scope)?;
        crate::capabilities::query_items(access.cx, self.call_deadline, &query)
    }

    fn write_media_segments(
        &mut self,
        item_id: String,
        segments: Vec<types::MediaSegment>,
    ) -> Result<(), String> {
        let access = self.access("write-media-segments")?;
        access.check_permission("write media segments", |p| p.is_administrator)?;
        access.check_items(std::slice::from_ref(&item_id))?;
        // Each plugin writes under its own provider id, so replacement can
        // never touch another provider's (or a user's) segments.
        let provider_id = format!("wasm:{}", self.plugin_id);
        crate::capabilities::write_media_segments_from_plugin(
            access.cx,
            &self.plugin_name,
            &provider_id,
            self.state_path.as_deref(),
            &item_id,
            &segments,
        )
        .map(|outcome| {
            self.segment_policy_skipped |=
                outcome == crate::capabilities::SegmentWriteOutcome::PolicySkipped;
        })
    }
}
