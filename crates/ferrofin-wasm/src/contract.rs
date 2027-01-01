//! Which versions of the `ferrofin:plugin` contract this host speaks, and how
//! it tells them apart.
//!
//! The host is written against the newest version only. A plugin built for an
//! older supported one runs through that version's adapter
//! ([`v0_5`](crate::bindings::v0_5)), so the same checks and limits apply to
//! it. The support rule: the newest contract version and the two before it,
//! each for at least two feature releases (docs/EXTENSIONS.md).

use wasmtime::component::types::ComponentItem;
use wasmtime::component::{
    Component, ComponentNamedList, Instance, Lift, Linker, Lower, TypedFunc,
};
use wasmtime::{Engine, Store};

use crate::bindings::v0_5::{self, Convert as _};
use crate::bindings::{HostState, Plugin, PluginPre, types};

/// The newest plugin contract: the `ferrofin:plugin` world version of
/// `wit/ferrofin-plugin.wit` (a test guards against drift).
pub const PLUGIN_ABI: &str = "ferrofin:plugin@0.6.0";

/// The contract [`v0_5`] adapts.
pub(crate) const ABI_0_5: &str = "ferrofin:plugin@0.5.0";

/// Every contract version this build loads, newest first. A repository
/// manifest's `targetAbi` must be one of them.
pub const SUPPORTED_ABIS: [&str; 2] = [PLUGIN_ABI, ABI_0_5];

/// The version alone, as an administrator reads it: `0.5.0` for
/// `ferrofin:plugin@0.5.0`.
pub(crate) fn abi_version(abi: &str) -> &str {
    abi.rsplit('@').next().unwrap_or(abi)
}

/// Why a component built for `abi`, which this build does not speak, is not
/// started, and what to do about it.
pub(crate) fn unsupported_reason(abi: &str) -> String {
    let numbers = |abi| {
        abi_version(abi)
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect::<Vec<u64>>()
    };
    let remedy = if numbers(abi) > numbers(PLUGIN_ABI) {
        "Needs a newer Ferrofin"
    } else {
        "Needs an update"
    };
    format!(
        "{remedy}: built for plugin interface {}, and this server supports {}",
        abi_version(abi),
        SUPPORTED_ABIS.map(abi_version).join(" and ")
    )
}

/// Why a component cannot run on this host.
#[derive(Debug)]
pub enum Refused {
    /// It was built for this contract version, which the build does not speak.
    Unsupported(String),
    /// It is no `ferrofin:plugin` component, breaks the contract it names, or
    /// failed one of its loading calls.
    Broken(wasmtime::Error),
}

impl From<wasmtime::Error> for Refused {
    fn from(err: wasmtime::Error) -> Self {
        Self::Broken(err)
    }
}

/// The contract version a component names. Guest toolchains import the `host`
/// and `types` interfaces of the version they were given. `None` for a
/// component that imports neither.
///
/// The name decides, not a type check: two versions can agree on every type,
/// and wasmtime links a types-only import of a version it was never given.
fn declared_abi(engine: &Engine, component: &Component) -> Option<String> {
    component
        .component_type()
        .imports(engine)
        .find_map(|(name, _)| {
            let (_, version) = name.strip_prefix("ferrofin:plugin/")?.split_once('@')?;
            Some(format!("ferrofin:plugin@{version}"))
        })
}

/// The host functions a component imports. Guest toolchains leave out the ones
/// its code never calls.
fn imported_functions(engine: &Engine, component: &Component) -> Vec<String> {
    let ty = component.component_type();
    let host = ty
        .imports(engine)
        .find(|(name, _)| name.starts_with("ferrofin:plugin/host@"));
    match host {
        Some((_, item)) => match item.ty {
            ComponentItem::ComponentInstance(host) => host
                .exports(engine)
                .map(|(name, _)| name.to_owned())
                .collect(),
            _ => Vec::new(),
        },
        None => Vec::new(),
    }
}

/// A component checked against the contract it was built for, ready to
/// instantiate as often as needed. No guest code has run yet.
pub struct GuestPre {
    pre: Linked,
    imports: Vec<String>,
}

/// The component, linked as the contract it was built for types it.
enum Linked {
    V0_6(PluginPre<HostState>),
    V0_5(v0_5::PluginPre<HostState>),
}

impl GuestPre {
    /// Finds the contract `component` was built for (the newest when it names
    /// none) and checks it against that version's imports and exports.
    ///
    /// # Errors
    /// [`Refused::Unsupported`] for a version this build does not speak,
    /// [`Refused::Broken`] when an import or export does not match.
    pub fn new(
        engine: &Engine,
        linker: &Linker<HostState>,
        component: &Component,
    ) -> Result<Self, Refused> {
        let abi = declared_abi(engine, component);
        let pre = match abi.as_deref().unwrap_or(PLUGIN_ABI) {
            PLUGIN_ABI => Linked::V0_6(PluginPre::new(linker.instantiate_pre(component)?)?),
            ABI_0_5 => Linked::V0_5(v0_5::PluginPre::new(linker.instantiate_pre(component)?)?),
            other => return Err(Refused::Unsupported(other.to_owned())),
        };
        Ok(Self {
            pre,
            imports: imported_functions(engine, component),
        })
    }

    /// The contract version the component was built for, one of
    /// [`SUPPORTED_ABIS`].
    #[must_use]
    pub fn abi(&self) -> &'static str {
        match self.pre {
            Linked::V0_6(_) => PLUGIN_ABI,
            Linked::V0_5(_) => ABI_0_5,
        }
    }

    /// Instantiates the component in `store`, which runs its start code.
    ///
    /// # Errors
    /// A trap or a limit hit while instantiating.
    pub fn instantiate(&self, store: &mut Store<HostState>) -> wasmtime::Result<Guest> {
        let instance_pre = match &self.pre {
            Linked::V0_6(pre) => pre.instance_pre(),
            Linked::V0_5(pre) => pre.instance_pre(),
        };
        let instance = instance_pre.instantiate(&mut *store)?;
        let exports = match self.pre {
            Linked::V0_6(_) => Exports::V0_6(Plugin::new(&mut *store, &instance)?),
            Linked::V0_5(_) => Exports::V0_5(v0_5::Plugin::new(&mut *store, &instance)?),
        };
        Ok(Guest {
            instance,
            exports,
            imports: self.imports.clone(),
        })
    }
}

/// A running plugin. Its calls speak the newest contract whatever version it
/// was built for, so no caller needs to know which one that is.
pub struct Guest {
    instance: Instance,
    exports: Exports,
    imports: Vec<String>,
}

/// The world's exports, as the contract the plugin was built for types them.
enum Exports {
    V0_6(Plugin),
    V0_5(v0_5::Plugin),
}

/// Calls the world export `$call` with arguments every version passes as they
/// are, converting an older version's answer.
macro_rules! call {
    ($guest:ident, $call:ident($($arg:expr),*)) => {
        match &$guest.exports {
            Exports::V0_6(plugin) => plugin.$call($($arg),*),
            Exports::V0_5(plugin) => plugin.$call($($arg),*).map(v0_5::Convert::convert),
        }
    };
}

/// The `remote-search` export of the `identify` world.
pub type RemoteSearch =
    TypedFunc<(types::SearchRequest,), (Result<Vec<types::SearchResult>, String>,)>;

/// The optional sources a plugin is, each a world of the contract.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sources {
    /// It has the `subtitles` world.
    pub subtitles: bool,
    /// It has the `lyrics` world.
    pub lyrics: bool,
    /// It has the `similar` world.
    pub similar: bool,
}

/// One method per world export, documented in the contract
/// (`wit/ferrofin-plugin.wit`). Each fails only when the guest traps or
/// overruns a limit; a guest's own error is in the answer.
#[allow(clippy::missing_errors_doc)] // said once, above
impl Guest {
    /// The plugin's identity, asked before anything else.
    pub fn call_descriptor(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<types::PluginDescriptor> {
        call!(self, call_descriptor(store))
    }

    /// The configuration a plugin starts with, as JSON.
    pub fn call_default_config(&self, store: &mut Store<HostState>) -> wasmtime::Result<String> {
        call!(self, call_default_config(store))
    }

    /// The background tasks the plugin contributes.
    pub fn call_tasks(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<Vec<types::TaskDescriptor>> {
        call!(self, call_tasks(store))
    }

    /// The settings pages the plugin ships.
    pub fn call_config_pages(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<Vec<types::ConfigPage>> {
        call!(self, call_config_pages(store))
    }

    /// The changes the plugin declares to served `/web` files.
    pub fn call_web_transforms(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<Vec<types::WebTransform>> {
        call!(self, call_web_transforms(store))
    }

    /// The item kinds the plugin analyzes.
    pub fn call_scan_targets(&self, store: &mut Store<HostState>) -> wasmtime::Result<Vec<String>> {
        call!(self, call_scan_targets(store))
    }

    /// The metadata provider the plugin is, if it is one.
    pub fn call_provider_info(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<Option<types::ProviderDescriptor>> {
        call!(self, call_provider_info(store))
    }

    /// The public hosts the plugin may fetch from.
    pub fn call_declared_egress(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<Vec<String>> {
        call!(self, call_declared_egress(store))
    }

    /// The access groups the plugin declares, by name. `None` for a plugin
    /// built before plugins declared them.
    pub fn call_declared_access(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<Option<Vec<String>>> {
        match &self.exports {
            Exports::V0_6(plugin) => plugin.call_declared_access(store).map(Some),
            Exports::V0_5(_) => Ok(None),
        }
    }

    /// The host functions the plugin can call at all: those it imports.
    #[must_use]
    pub fn imported_functions(&self) -> &[String] {
        &self.imports
    }

    /// Who may open which of the plugin's pages. No rule for a plugin built
    /// before there were any.
    pub fn call_web_access(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<Vec<types::WebAccessRule>> {
        match &self.exports {
            Exports::V0_6(plugin) => plugin.call_web_access(store),
            Exports::V0_5(_) => Ok(Vec::new()),
        }
    }

    /// Runs one step of one of the plugin's tasks. A plugin built for 0.5.0
    /// runs a whole task in one call.
    pub fn call_run_task(
        &self,
        store: &mut Store<HostState>,
        task_id: &str,
        cursor: Option<&str>,
    ) -> wasmtime::Result<Result<types::TaskStep, String>> {
        match &self.exports {
            Exports::V0_6(plugin) => plugin.call_run_task(store, task_id, cursor),
            Exports::V0_5(plugin) => plugin
                .call_run_task(store, task_id)
                .map(|outcome| outcome.map(|()| types::TaskStep::Done)),
        }
    }

    /// Hands the plugin one server event.
    pub fn call_on_event(
        &self,
        store: &mut Store<HostState>,
        name: &str,
        json: &str,
    ) -> wasmtime::Result<()> {
        call!(self, call_on_event(store, name, json))
    }

    /// Answers one request to the plugin's own URL space.
    pub fn call_handle_request(
        &self,
        store: &mut Store<HostState>,
        request: types::PluginRequest,
    ) -> wasmtime::Result<types::PluginResponse> {
        match &self.exports {
            Exports::V0_6(plugin) => plugin.call_handle_request(store, &request),
            Exports::V0_5(plugin) => plugin
                .call_handle_request(store, &request.convert())
                .map(v0_5::Convert::convert),
        }
    }

    /// The artwork the plugin offers for an item.
    pub fn call_remote_images(
        &self,
        store: &mut Store<HostState>,
        request: types::MetadataRequest,
    ) -> wasmtime::Result<Result<Vec<types::ImageCandidate>, String>> {
        match &self.exports {
            Exports::V0_6(plugin) => plugin.call_remote_images(store, &request),
            Exports::V0_5(plugin) => plugin
                .call_remote_images(store, &request.item.convert())
                .map(v0_5::Convert::convert),
        }
    }

    /// Has the plugin analyze one item.
    pub fn call_scan_media(
        &self,
        store: &mut Store<HostState>,
        item: types::ItemSummary,
    ) -> wasmtime::Result<Result<(), String>> {
        match &self.exports {
            Exports::V0_6(plugin) => plugin.call_scan_media(store, &item),
            Exports::V0_5(plugin) => plugin.call_scan_media(store, &item.convert()),
        }
    }

    /// The metadata the plugin has for an item.
    pub fn call_metadata_lookup(
        &self,
        store: &mut Store<HostState>,
        request: types::MetadataRequest,
    ) -> wasmtime::Result<Result<Option<types::MetadataResult>, String>> {
        match &self.exports {
            Exports::V0_6(plugin) => plugin.call_metadata_lookup(store, &request),
            Exports::V0_5(plugin) => {
                let ids = request.item.provider_ids.clone();
                plugin
                    .call_metadata_lookup(store, &request.item.convert(), &ids)
                    .map(v0_5::Convert::convert)
            }
        }
    }

    /// The plugin's Identify search. `None` for a plugin without the
    /// `identify` world.
    pub fn remote_search(
        &self,
        store: &mut Store<HostState>,
    ) -> wasmtime::Result<Option<RemoteSearch>> {
        self.optional_export(store, "remote-search")
    }

    /// What the plugin finds for an Identify search: nothing when it has none.
    pub fn call_remote_search(
        &self,
        store: &mut Store<HostState>,
        request: types::SearchRequest,
    ) -> wasmtime::Result<Result<Vec<types::SearchResult>, String>> {
        match self.remote_search(store)? {
            Some(search) => search.call(store, (request,)).map(|(found,)| found),
            None => Ok(Ok(Vec::new())),
        }
    }

    /// The optional sources a plugin is: each of the `subtitles`, `lyrics` and
    /// `similar` worlds it has.
    pub fn sources(&self, store: &mut Store<HostState>) -> wasmtime::Result<Sources> {
        Ok(Sources {
            subtitles: self.answers::<types::SubtitleRequest, Vec<types::SubtitleResult>>(
                store,
                "subtitle-search",
            )? && self
                .answers::<String, types::SubtitleFile>(store, "subtitle-download")?,
            lyrics: self
                .answers::<types::LyricRequest, Vec<types::LyricResult>>(store, "lyric-search")?
                && self.answers::<String, Option<types::LyricFile>>(store, "lyric-download")?,
            similar: self.answers::<types::SimilarRequest, Vec<types::SimilarResult>>(
                store,
                "similar-lookup",
            )?,
        })
    }

    /// Subtitles for a video, when it is a source of them.
    pub fn call_subtitle_search(
        &self,
        store: &mut Store<HostState>,
        request: types::SubtitleRequest,
    ) -> wasmtime::Result<Result<Vec<types::SubtitleResult>, String>> {
        self.call_optional(store, "subtitle-search", request)
    }

    /// The subtitle a search called `id`.
    pub fn call_subtitle_download(
        &self,
        store: &mut Store<HostState>,
        id: String,
    ) -> wasmtime::Result<Result<types::SubtitleFile, String>> {
        self.call_optional(store, "subtitle-download", id)
    }

    /// Lyrics for a track, when it is a source of them.
    pub fn call_lyric_search(
        &self,
        store: &mut Store<HostState>,
        request: types::LyricRequest,
    ) -> wasmtime::Result<Result<Vec<types::LyricResult>, String>> {
        self.call_optional(store, "lyric-search", request)
    }

    /// The lyrics a search called `id`.
    pub fn call_lyric_download(
        &self,
        store: &mut Store<HostState>,
        id: String,
    ) -> wasmtime::Result<Result<Option<types::LyricFile>, String>> {
        self.call_optional(store, "lyric-download", id)
    }

    /// Titles like the given one, when it names any.
    pub fn call_similar_lookup(
        &self,
        store: &mut Store<HostState>,
        request: types::SimilarRequest,
    ) -> wasmtime::Result<Result<Vec<types::SimilarResult>, String>> {
        self.call_optional(store, "similar-lookup", request)
    }

    /// Whether the plugin has the optional export `name`, which takes a `Q` and
    /// answers with an `A` or an error.
    fn answers<Q, A>(&self, store: &mut Store<HostState>, name: &str) -> wasmtime::Result<bool>
    where
        (Q,): ComponentNamedList + Lower,
        (Result<A, String>,): ComponentNamedList + Lift,
    {
        self.optional_export::<(Q,), (Result<A, String>,)>(store, name)
            .map(|export| export.is_some())
    }

    /// Calls the optional export `name`.
    fn call_optional<Q, A>(
        &self,
        store: &mut Store<HostState>,
        name: &str,
        asked: Q,
    ) -> wasmtime::Result<Result<A, String>>
    where
        (Q,): ComponentNamedList + Lower,
        (Result<A, String>,): ComponentNamedList + Lift,
    {
        match self.optional_export::<(Q,), (Result<A, String>,)>(store, name)? {
            Some(export) => export.call(store, (asked,)).map(|(answer,)| answer),
            None => Ok(Err(format!("the plugin has no `{name}`"))),
        }
    }

    /// Looks up an export the contract gained after a release, which a plugin
    /// built earlier does not have: `None` when it is absent.
    ///
    /// # Errors
    /// The export exists with other parameter or result types.
    pub fn optional_export<P, R>(
        &self,
        store: &mut Store<HostState>,
        name: &str,
    ) -> wasmtime::Result<Option<TypedFunc<P, R>>>
    where
        P: ComponentNamedList + Lower,
        R: ComponentNamedList + Lift,
    {
        self.instance
            .get_func(&mut *store, name)
            .map(|func| func.typed(&*store))
            .transpose()
    }
}
