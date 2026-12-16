//! The **Merge Versions** extension — a compiled-in port of
//! [`jellyfin-plugin-mergeversions`](https://github.com/danieladov/jellyfin-plugin-mergeversions)
//! (GUID `f21bbed8-3a97-4d8b-88b2-48aaa65427cb`), faithful to upstream 12.0
//! (`e6f58d6`).
//!
//! Groups multiple video files of the same movie/episode into one item with
//! selectable versions by pointing each alternate's `PrimaryVersionId` at a
//! primary. Ported surface, grouped here so the whole plugin lives in one
//! place:
//! - [`MergeVersionsService`] — the bulk scans (upstream
//!   `MergeVersionsManager`): movies grouped by `Tmdb` id, episodes by the
//!   provider-first merge key, with the config-driven excluded-locations and
//!   inactive-library eligibility filters and the transitive version-group
//!   expansion of `GetAllAlternateVersions`;
//! - [`MergeVersionsExtension`] — the `/Plugins` presentation, the vendored
//!   upstream settings page, and the two dashboard tasks (upstream
//!   `MergeMoviesTask`/`MergeEpisodesTask`, 24-hour interval);
//! - the four `/MergeVersions/*` routes stay in `ferrofin-api` (the thin HTTP
//!   seam) and reach [`MergeVersionsService`] through the
//!   [`MergeVersionsManager`] trait.
//!
//! Accepted divergences from the C# (see `docs/PLUGINS_UPSTREAM.md`):
//! - Movie merging is scoped to the owning library (`TopParentId`): upstream
//!   groups movies by `Tmdb` id alone, which merges the same film across two
//!   libraries (e.g. hot/cold storage tiers) and hides one copy behind the
//!   other. The bulk movie task self-heals existing cross-library links
//!   between `Tmdb`-carrying movies, and a group's expansion drops any
//!   member it reaches outside the group's library — unlinking it only when
//!   it points back *into* that library, never breaking a group that lives
//!   wholly elsewhere. Two consequences to know: the separate-4K-library
//!   setup, where upstream's `Tmdb`-only key deliberately offered both
//!   copies as versions of one item, is no longer served (there is no
//!   opt-out — `LocationsExcluded` is the only knob the settings page has);
//!   and a cross-library group made by hand through
//!   `POST /Videos/MergeVersions` is undone by the next nightly run when
//!   both copies carry a `Tmdb` id, which logs what it unlinked.
//! - The episode merge key is scoped to the series *row*
//!   (`SeriesPresentationUniqueKey`), not the series name: upstream's
//!   name-scoped key merges episodes across the two series a show gets when it
//!   exists in two libraries (e.g. hot/cold storage tiers), hiding each
//!   alternate from its own series' episode list and skewing season counts.
//!   The bulk episode task also self-heals: links whose key no longer matches
//!   their primary's are unlinked and regrouped within their own series.
//! - The episode key's title fallback (no provider id, no episode number)
//!   also carries the core resolver's version key read from the file name
//!   (`D{yyyyMMdd}` for a name by air date, `S{n}E{n}` for one with both
//!   numbers): upstream's (season, name, year) is the same for every airing
//!   of a show whose files are named by date, so the task merged a whole
//!   season of daily or weekly airings into one episode. The stored
//!   `PremiereDate` is not used: an NFO, or a row adopted from Jellyfin
//!   (server-local midnight), can store an airing's date on another day. A
//!   file name with no such key carries the file name without its extension,
//!   compared case-insensitively: the resolver's name cuts everything after a
//!   year or release clutter, so unnumbered, undated episodes such as
//!   `Show (1975) - Guest A` and `Show (1975) - Christmas Special` are both
//!   "Show", 1975, and upstream's key merged them. Two copies with one such
//!   name in different folders still merge, whatever their containers;
//!   copies whose names differ (`Pilot 1080p`, `Pilot 720p`) no longer do.
//!   Only a row with no path or no file name keeps upstream's key. The
//!   self-heal above releases the links the older keys made on the next run.
//!   It also undoes a group made by hand through `POST /Videos/MergeVersions`
//!   of two airings, of two copies only one of whose file names carries the
//!   key, or of two unnumbered, undated episodes whose file names differ; the
//!   playlist and collection entries that merge rerouted to the primary stay
//!   on it.
//! - Ferrofin models a version group solely by the `PrimaryVersionId` pointer;
//!   the upstream `OwnerId`/`LocalAlternateVersions`/`LinkedAlternateVersions`
//!   columns and the linked-child reroute are Jellyfin-internal representation
//!   with no Ferrofin equivalent.
//! - The upstream movie loops run their async merges inside `Parallel.ForEach`
//!   fire-and-forget lambdas (dropping errors); Ferrofin awaits sequentially.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_model::tasks::{TaskTriggerInfo, TaskTriggerInfoType};
use ferrofin_naming::common::NamingOptions;
use ferrofin_naming::video::VideoListResolver;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, VirtualFolderManager};
use ferrofin_traits::merge_versions::{MergeProgress, MergeVersionsManager};
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::{ItemPersistenceService, ItemRepository};
use ferrofin_traits::plugins::{PluginConfigPage, PluginDescriptor, PluginManager};
use ferrofin_traits::tasks::{ScheduledTask, TaskProgress};
use ferrofin_util::ticks::TICKS_PER_DAY;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::library_pages::{self, PAGE};
use crate::{Extension, ExtensionContext};

/// The Merge Versions plugin's stable id — the **upstream plugin's GUID**, so
/// the vendored settings page (which calls `getPluginConfiguration` with this
/// exact id) and existing dashboards recognize it.
pub const EXTENSION_ID: Uuid = Uuid::from_u128(0xf21b_bed8_3a97_4d8b_88b2_48aa_a654_27cb);

/// The Merge Versions plugin's settings file in Jellyfin's `plugins/configurations`, named after
/// its assembly (`BasePlugin<T>.ConfigurationFileName`), which `/Plugins`
/// reports and adoption imports.
pub const CONFIGURATION_FILE_NAME: &str = "Jellyfin.Plugin.MergeVersions.xml";

/// The plugin configuration — upstream `PluginConfiguration`: the library
/// locations excluded from the bulk scans (the settings page's checkbox list).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct MergeVersionsConfig {
    /// Absolute library locations whose items the bulk scans skip.
    pub locations_excluded: Vec<String>,
}

/// The `/Plugins` surface of the Merge Versions extension.
#[derive(Debug, Default, Clone, Copy)]
pub struct MergeVersionsExtension;

impl Extension for MergeVersionsExtension {
    fn id(&self) -> Uuid {
        EXTENSION_ID
    }

    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: EXTENSION_ID,
            name: "Merge Versions".to_owned(),
            // The upstream plugin version the port (and its vendored settings
            // page) tracks.
            version: "12.0.0.0".to_owned(),
            description: "Automatically groups multiple files of the same movie or episode \
                          into one item with selectable versions."
                .to_owned(),
            enabled: true,
            has_image: false,
            can_uninstall: false,
            configuration_file_name: Some(CONFIGURATION_FILE_NAME.to_owned()),
        }
    }

    fn default_config(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(&MergeVersionsConfig::default())
            .unwrap_or_else(|_| b"{}".to_vec())
    }

    fn config_pages(&self) -> Vec<PluginConfigPage> {
        // The upstream plugin's own settings page (vendored by `build.rs`);
        // upstream's `GetPages` does not enable it in the main menu.
        vec![PluginConfigPage {
            name: "Merge Versions".to_owned(),
            bytes: include_bytes!(concat!(
                env!("OUT_DIR"),
                "/mergeversions/configurationpage.html"
            ))
            .to_vec(),
            enable_in_main_menu: false,
            content_type: None,
            display_name: None,
            menu_icon: None,
        }]
    }

    fn tasks(&self, cx: &ExtensionContext) -> Vec<Arc<dyn ScheduledTask>> {
        vec![
            Arc::new(MergeMoviesTask {
                service: Arc::clone(&cx.merge_versions),
                plugins: Arc::clone(&cx.plugins),
            }),
            Arc::new(MergeEpisodesTask {
                service: Arc::clone(&cx.merge_versions),
                plugins: Arc::clone(&cx.plugins),
            }),
        ]
    }
}

/// The merge tasks' shared default trigger: every 24 hours, as upstream.
///
/// There used to be a `StartupTrigger` here as well, justified by "the interval
/// clock resets on every boot, so a server that restarts more often than daily
/// would otherwise never run the merge at all". That was true, and it was a
/// scheduler bug rather than a reason to diverge: `trigger_due` anchored the
/// interval on the scheduler's own start time, which is always "now" at boot.
/// The anchor is the last completion now, so a daily task stays daily across
/// restarts and this trigger needs no help.
///
/// Merging alternate versions REWRITES the library, so running it on every boot
/// is a mutation nobody asked for — but be precise about what removing the
/// trigger buys. This extension is enabled by default, and a data directory
/// adopted from Jellyfin carries no Ferrofin task-result file, so on the FIRST
/// boot after adoption both tasks still run unasked: at `boot + ~1h` (the
/// never-run branch) instead of `boot + 3s`. It is the second and every
/// subsequent boot that stops rewriting the library. Preventing the first run
/// outright would mean gating library-mutating tasks out of the never-run
/// branch entirely — a bigger decision than this change.
fn default_triggers() -> Vec<TaskTriggerInfo> {
    vec![TaskTriggerInfo {
        type_: TaskTriggerInfoType::IntervalTrigger,
        interval_ticks: Some(TICKS_PER_DAY),
        ..TaskTriggerInfo::default()
    }]
}

/// Whether the Merge Versions plugin is currently enabled (live toggle).
async fn plugin_enabled(plugins: &Arc<dyn PluginManager>) -> bool {
    matches!(
        plugins.get_plugin(EXTENSION_ID).await,
        Ok(Some(p)) if p.enabled
    )
}

/// The "Merge All Movies" dashboard task — upstream `MergeMoviesTask`.
struct MergeMoviesTask {
    service: Arc<dyn MergeVersionsManager>,
    plugins: Arc<dyn PluginManager>,
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for MergeMoviesTask {
    fn key(&self) -> &str {
        "MergeMoviesTask"
    }
    fn name(&self) -> &str {
        "Merge All Movies"
    }
    fn description(&self) -> &str {
        "Scans all libraries to merge repeated movies"
    }
    fn category(&self) -> &str {
        "Merge Versions"
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        default_triggers()
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // Gate on the plugin being enabled (live toggle — no restart needed).
        if !plugin_enabled(&self.plugins).await {
            tracing::debug!("merge versions disabled; skipping movie merge");
            return Ok(());
        }
        let report = |p: f64| progress.report(p);
        self.service.merge_movies(Some(&report)).await
    }
}

/// The "Merge All Episodes" dashboard task — upstream `MergeEpisodesTask`.
struct MergeEpisodesTask {
    service: Arc<dyn MergeVersionsManager>,
    plugins: Arc<dyn PluginManager>,
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for MergeEpisodesTask {
    fn key(&self) -> &str {
        "MergeEpisodesTask"
    }
    fn name(&self) -> &str {
        "Merge All Episodes"
    }
    fn description(&self) -> &str {
        "Merges all repeated episodes"
    }
    fn category(&self) -> &str {
        "Merge Versions"
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        default_triggers()
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        if !plugin_enabled(&self.plugins).await {
            tracing::debug!("merge versions disabled; skipping episode merge");
            return Ok(());
        }
        let report = |p: f64| progress.report(p);
        self.service.merge_episodes(Some(&report)).await
    }
}

/// The concrete [`MergeVersionsManager`] — port of the upstream
/// `MergeVersionsManager` over Ferrofin's persistence seams.
pub struct MergeVersionsService {
    items: Arc<dyn ItemRepository>,
    persistence: Arc<dyn ItemPersistenceService>,
    library: Arc<dyn LibraryManager>,
    virtual_folders: Arc<dyn VirtualFolderManager>,
    plugins: Arc<dyn PluginManager>,
    /// Held for the whole of a bulk merge or split. Each rewrites version
    /// links across the library, so two interleaving (a route and a daily
    /// task, or two route calls) would leave the links in whichever mix of
    /// both runs wrote last; a second call waits for the first instead.
    /// Upstream has no such lock. The routes and both tasks share this
    /// service, so this one lock covers every caller.
    bulk_run: tokio::sync::Mutex<()>,
}

impl MergeVersionsService {
    /// Builds the service over the item repository/persistence (read + link
    /// writes), the library manager (the paged eligible-item reads, group
    /// unlinking), the virtual-folder manager (the inactive-library check),
    /// and the plugin manager (enabled flag + `LocationsExcluded`
    /// configuration, read live on every scan).
    #[must_use]
    pub fn new(
        items: Arc<dyn ItemRepository>,
        persistence: Arc<dyn ItemPersistenceService>,
        library: Arc<dyn LibraryManager>,
        virtual_folders: Arc<dyn VirtualFolderManager>,
        plugins: Arc<dyn PluginManager>,
    ) -> Self {
        Self {
            items,
            persistence,
            library,
            virtual_folders,
            plugins,
            bulk_run: tokio::sync::Mutex::new(()),
        }
    }

    /// Errors with [`ServiceError::NotFound`] while the plugin is disabled —
    /// the observable behavior of a Jellyfin server whose disabled plugin's
    /// controller is not registered (its routes 404).
    async fn ensure_enabled(&self) -> Result<(), ServiceError> {
        if plugin_enabled(&self.plugins).await {
            Ok(())
        } else {
            Err(ServiceError::not_found(
                "the Merge Versions plugin is disabled",
            ))
        }
    }

    /// Loads the persisted configuration, falling back to defaults.
    async fn config(&self) -> MergeVersionsConfig {
        match self.plugins.get_plugin_configuration(EXTENSION_ID).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => MergeVersionsConfig::default(),
        }
    }

    /// Every non-virtual item of `kind` that passes the upstream `IsEligible`
    /// filters (upstream `GetMoviesFromLibrary` / `GetEpisodesFromLibrary`):
    /// not under an excluded location, and — for movies only — not in an
    /// inactive library (its parent folder must sit under some
    /// virtual-folder location), each as `keep` projects it.
    ///
    /// Upstream holds the whole list. Here the rows are read a page at a time
    /// from a snapshot of the ids ([`crate::library_pages`]) and only what
    /// `keep` returns is kept, so a large library is never held whole.
    async fn eligible_items<T: Send>(
        &self,
        kind: BaseItemKind,
        mut keep: impl FnMut(&BaseItemEntity) -> Option<T> + Send,
    ) -> Result<Vec<T>, ServiceError> {
        let excluded = self.config().await.locations_excluded;
        let folders = self.virtual_folders.get_virtual_folders().await?;
        let query = InternalItemsQuery {
            include_item_types: vec![kind],
            is_virtual_item: Some(false),
            recursive: true,
            // The general query hides merged alternates (`PrimaryVersionId
            // IS NULL`); the bulk scans must see them — upstream's query
            // does — or already-linked versions are invisible to the
            // existing-primary probe, the movies' any-unmerged filter, and
            // the episode self-heal pass.
            include_owned_items: true,
            ..Default::default()
        };
        let mut kept = Vec::new();
        for page in self.library.get_item_ids(&query).await?.chunks(PAGE) {
            for item in library_pages::rows(self.library.as_ref(), &query, page).await? {
                // Upstream's query keeps owned rows out (`TranslateQuery`'s
                // `OwnerId == null || ExtraType != null`): a stacked part or a
                // local alternate belongs to its primary's file group, which
                // the scan writes, and is never merged on its own.
                if is_owned_version(&item)
                    || in_excluded_location(&excluded, item.path.as_deref())
                    || (kind == BaseItemKind::Movie
                        && in_inactive_library(&folders, item.path.as_deref()))
                {
                    continue;
                }
                kept.extend(keep(&item));
            }
        }
        Ok(kept)
    }

    /// Expands a set of items to the union of their existing version groups —
    /// port of `GetAllAlternateVersions`: from each item, follow its
    /// `PrimaryVersionId` pointer up and every row pointing at it down, to
    /// fixpoint. Merging into an already-merged item thus re-groups the whole
    /// family instead of nesting groups.
    ///
    /// An owned row (a stacked part or a local alternate,
    /// [`is_owned_version`]) is never a member — upstream's
    /// `GetAllAlternateVersions` lists linked versions only — but the
    /// members it is a version of are returned as the second set: a video
    /// with local versions has `MediaSourceCount > 1`, which the primary
    /// choice reads. The walk goes on through an owned row, up and down: a
    /// merge left on a version a scan later grouped under another primary
    /// points at that local version, one level below the group's primary.
    /// Each row is walked once, so a pointer chain that loops ends.
    async fn expand_group(
        &self,
        seed: &[BaseItemEntity],
    ) -> Result<(HashMap<String, BaseItemEntity>, HashSet<String>), ServiceError> {
        let mut group: HashMap<String, BaseItemEntity> = HashMap::new();
        let mut local: HashSet<String> = HashSet::new();
        let mut walked: HashSet<String> = HashSet::new();
        let mut pending: VecDeque<BaseItemEntity> = seed.iter().cloned().collect();
        while let Some(item) = pending.pop_front() {
            if !walked.insert(item.id.clone()) {
                continue;
            }
            if let Some(pid) = item.primary_version_id.as_deref()
                && !walked.contains(pid)
                && let Ok(pid) = Uuid::parse_str(pid)
                && let Some(primary) = self.items.retrieve_item(pid).await?
            {
                pending.push_back(primary);
            }
            let owned = is_owned_version(&item);
            if let Ok(id) = Uuid::parse_str(&item.id) {
                for alt in self.items.get_items_by_primary_version(id).await? {
                    if is_owned_version(&alt) && !owned {
                        local.insert(item.id.clone());
                    }
                    if !walked.contains(&alt.id) {
                        pending.push_back(alt);
                    }
                }
            }
            if !owned {
                group.insert(item.id.clone(), item);
            }
        }
        Ok((group, local))
    }

    /// Merges one duplicate group — port of the upstream private
    /// `MergeVersions`: resolve + order by id, expand to the full existing
    /// groups, pick the primary, and point every other member's
    /// `PrimaryVersionId` at it. Fewer than two resolvable items is a silent
    /// no-op (the C# returns), unlike the strict `POST /Videos/MergeVersions`
    /// route.
    ///
    /// `scope`, when given, is the library ([`library_key`], read against
    /// the configured libraries) the group belongs to: expansion can walk a
    /// stale pointer out of that library, and any member it drags in from
    /// elsewhere is unlinked and dropped instead of re-merged. Callers with no
    /// library scope (episodes, whose merge key is already series-scoped) pass
    /// `None` for upstream's semantics.
    async fn merge_group(
        &self,
        ids: &[Uuid],
        scope: Option<(&str, &[VirtualFolderInfo])>,
    ) -> Result<(), ServiceError> {
        let mut items = Vec::new();
        for &id in ids {
            if let Some(row) = self.items.retrieve_item(id).await? {
                items.push(row);
            }
        }
        items.retain(|item| !is_owned_version(item));
        items.sort_by(|a, b| a.id.cmp(&b.id));
        items.dedup_by(|a, b| a.id == b.id);
        if items.len() < 2 {
            return Ok(());
        }

        let (mut group, local) = self.expand_group(&items).await?;
        if let Some((scope, folders)) = scope {
            let foreign: Vec<BaseItemEntity> = group
                .values()
                // The empty scope is the unscoped bucket: it matches exactly
                // the movies in no library, the same way grouping keys them.
                .filter(|item| library_key(folders, item) != scope)
                .cloned()
                .collect();
            for item in &foreign {
                group.remove(&item.id);
            }
            for item in &foreign {
                // Only the links that reach *into* this library are ours to
                // cut: leaving one there would keep the foreign copy hidden
                // in its own library, and unlinked its own scan regroups it.
                // A foreign item pointing at another foreign item is a group
                // in that library — expansion merely walked through it, and
                // breaking it would strand rows this scan can never repair.
                if let Some(pid) = item.primary_version_id.as_deref()
                    && group.contains_key(pid)
                    && let Ok(id) = Uuid::parse_str(&item.id)
                {
                    self.persistence.set_primary_version_id(id, None).await?;
                }
            }
            items.retain(|item| group.contains_key(&item.id));
            if items.len() < 2 {
                return Ok(());
            }
        }

        // Primary selection: the first supplied item (id order) that already
        // owns alternates and is not itself an alternate — the C#
        // `MediaSourceCount > 1 && !PrimaryVersionId.HasValue` probe — else
        // plain files before 3D and disc videos, then the widest.
        let owns_alternates = |item: &BaseItemEntity| {
            local.contains(&item.id)
                || group
                    .values()
                    .any(|other| other.primary_version_id.as_deref() == Some(item.id.as_str()))
        };
        let primary = items
            .iter()
            .find(|i| i.primary_version_id.is_none() && owns_alternates(i))
            .unwrap_or_else(|| &items[ferrofin_db::item_data::preferred_primary_version(&items)]);
        let primary_id = primary.id.clone();

        // Targeted single-column writes: the group rows were loaded to decide
        // the linkage, and a full-row save would write every other column back
        // stale — a scan or metadata refresh running concurrently (the bulk
        // tasks share the nightly window with RefreshLibrary) would have its
        // writes for these rows silently reverted.
        let Ok(primary_uuid) = Uuid::parse_str(&primary_id) else {
            return Ok(());
        };
        for item in group.values() {
            let Ok(id) = Uuid::parse_str(&item.id) else {
                continue;
            };
            if item.id == primary_id {
                if item.primary_version_id.is_some() {
                    self.persistence.set_primary_version_id(id, None).await?;
                }
            } else if item.primary_version_id.as_deref() != Some(primary_id.as_str()) {
                self.persistence
                    .set_primary_version_id(id, Some(primary_uuid))
                    .await?;
            }
        }
        // One per group, and the episode merge passes merged groups again on
        // every run: the scan's line counts them at info (LOGGING.md rule 1).
        tracing::debug!(
            merged = group.len() - 1,
            primary = %primary_id,
            "merge versions: merged alternate versions into primary"
        );
        Ok(())
    }

    /// Splits every item in `ids` from its version group, tolerating items
    /// that vanished mid-scan (the C# null-checks `GetItemById`).
    async fn split_each(
        &self,
        ids: &[Uuid],
        progress: Option<MergeProgress<'_>>,
    ) -> Result<(), ServiceError> {
        for (index, &id) in ids.iter().enumerate() {
            report(progress, percent(index, ids.len()));
            match self.library.remove_alternate_sources(id).await {
                Ok(()) | Err(ServiceError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }
        report(progress, 100.0);
        Ok(())
    }
}

/// What the movie merge reads of an eligible movie.
struct EligibleMovie {
    /// Its stored id.
    id: String,
    /// The primary it is a version of, if any.
    primary_version_id: Option<String>,
    /// Its [`library_key`]: empty for a movie in no library.
    library: String,
}

/// What the episode merge reads of an eligible episode.
struct EligibleEpisode {
    /// Its id.
    id: Uuid,
    /// Its lowercased [`episode_merge_key`].
    key: String,
    /// The primary it is a version of, if any.
    primary_version_id: Option<Uuid>,
}

/// The library `item` belongs to, as merging scopes it: the configured
/// library whose collection folder is its `TopParentId` or one of whose
/// locations holds it (a location's folder is the `TopParentId` of what it
/// holds, and two locations are one library), else the raw `TopParentId` —
/// empty when it has none.
fn library_key(folders: &[VirtualFolderInfo], item: &BaseItemEntity) -> String {
    ferrofin_model::entities_media::owning_library(
        folders,
        item.top_parent_id.as_deref(),
        item.path.as_deref(),
    )
    .and_then(|folder| folder.item_id.as_deref())
    .and_then(|id| Uuid::parse_str(id).ok())
    .map_or_else(
        || item.top_parent_id.clone().unwrap_or_default(),
        |id| id.simple().to_string(),
    )
}

#[async_trait]
impl MergeVersionsManager for MergeVersionsService {
    async fn merge_movies(&self, progress: Option<MergeProgress<'_>>) -> Result<(), ServiceError> {
        self.ensure_enabled().await?;
        let _bulk_run = self.bulk_run.lock().await;
        tracing::info!("merge versions: scanning for repeated movies");
        // The owning library per movie ([`library_key`]) — the merge scope. A
        // movie in no library (never scanned into one) is "unscoped": it
        // groups under the empty key with its own kind, and is never itself
        // healed, since it has no library to be in the wrong one of.
        let folders = self.virtual_folders.get_virtual_folders().await?;
        let movies = self
            .eligible_items(BaseItemKind::Movie, |movie| {
                Some(EligibleMovie {
                    id: movie.id.clone(),
                    primary_version_id: movie.primary_version_id.clone(),
                    library: library_key(&folders, movie),
                })
            })
            .await?;
        let tmdb: HashMap<Uuid, String> = self
            .items
            .get_items_with_provider_id("Tmdb")
            .await?
            .into_iter()
            .collect();
        let library_of: HashMap<&str, &str> = movies
            .iter()
            .filter(|m| !m.library.is_empty())
            .map(|m| (m.id.as_str(), m.library.as_str()))
            .collect();

        // Self-heal before grouping: unlink any alternate whose library
        // differs from its primary's (groups created before merging was
        // library-scoped). Without this pass those links never converge —
        // `expand_group` re-accretes them into every new group, and the
        // foreign copy stays hidden behind a primary in the other library.
        // Scoped to the Tmdb-carrying movies, the set this task manages: a
        // link between two movies it would never merge is not its to cut.
        // The primary may be outside the eligible set (excluded location,
        // inactive library), so misses are resolved with a direct read,
        // memoized — many alternates commonly share one primary.
        let mut healed: HashSet<Uuid> = HashSet::new();
        let mut fetched: HashMap<&str, Option<String>> = HashMap::new();
        for movie in &movies {
            let (Ok(id), Some(&lib), Some(pid)) = (
                Uuid::parse_str(&movie.id),
                library_of.get(movie.id.as_str()),
                movie.primary_version_id.as_deref(),
            ) else {
                continue;
            };
            if !tmdb.contains_key(&id) {
                continue;
            }
            let primary_lib = if let Some(&found) = library_of.get(pid) {
                Some(found)
            } else {
                if !fetched.contains_key(pid) {
                    let row = match Uuid::parse_str(pid) {
                        Ok(pid) => self.items.retrieve_item(pid).await?,
                        Err(_) => None,
                    };
                    // A primary that exists but sits in no library is
                    // "unscoped" — the same empty key grouping uses — so an
                    // alternate in a real library is still healed.
                    fetched.insert(pid, row.map(|p| library_key(&folders, &p)));
                }
                fetched[pid].as_deref()
            };
            if let Some(primary_lib) = primary_lib
                && lib != primary_lib
            {
                self.persistence.set_primary_version_id(id, None).await?;
                healed.insert(id);
            }
        }
        if !healed.is_empty() {
            tracing::info!(
                healed = healed.len(),
                "merge versions: unlinked movie versions merged across library boundaries"
            );
        }

        // Group the Tmdb-carrying movies by (library, that id), tracking
        // whether each group still has a member that is not already an
        // alternate (the upstream duplicate filter) — a movie the heal just
        // unlinked counts as unmerged, or its group would sit out until the
        // next run a day later. Scoping the key to the owning library is a
        // deliberate divergence from upstream, which groups by Tmdb id alone:
        // the same movie held in two libraries (e.g. a slow archive plus a
        // fast local copy) is two intentionally separate entries, and merging
        // them hides one behind the other.
        let mut groups: HashMap<(&str, &str), (Vec<Uuid>, bool)> = HashMap::new();
        for movie in &movies {
            let Ok(id) = Uuid::parse_str(&movie.id) else {
                continue;
            };
            let Some(value) = tmdb.get(&id) else {
                continue; // no Tmdb id → skipped (`ProviderIds.ContainsKey`)
            };
            let library = library_of
                .get(movie.id.as_str())
                .copied()
                .unwrap_or_default();
            let entry = groups.entry((library, value.as_str())).or_default();
            entry.0.push(id);
            entry.1 |= movie.primary_version_id.is_none() || healed.contains(&id);
        }
        let duplicates: Vec<(&str, Vec<Uuid>)> = groups
            .into_iter()
            .filter(|(_, (ids, any_unmerged))| ids.len() > 1 && *any_unmerged)
            .map(|((library, _), (ids, _))| (library, ids))
            .collect();
        tracing::info!(
            movies = movies.len(),
            duplicate_groups = duplicates.len(),
            "merge versions: movie scan"
        );

        for (index, (library, ids)) in duplicates.iter().enumerate() {
            report(progress, percent(index, duplicates.len()));
            self.merge_group(ids, Some((library, &folders))).await?;
        }
        report(progress, 100.0);
        Ok(())
    }

    async fn split_movies(&self, progress: Option<MergeProgress<'_>>) -> Result<(), ServiceError> {
        self.ensure_enabled().await?;
        let _bulk_run = self.bulk_run.lock().await;
        tracing::info!("merge versions: splitting all movies");
        // Upstream `SplitMovies` iterates `GetMoviesFromLibrary`, which keeps
        // only Tmdb-carrying eligible movies — the same set the merge scans.
        let movies = self
            .eligible_items(BaseItemKind::Movie, |movie| Uuid::parse_str(&movie.id).ok())
            .await?;
        let tmdb: HashMap<Uuid, String> = self
            .items
            .get_items_with_provider_id("Tmdb")
            .await?
            .into_iter()
            .collect();
        let ids: Vec<Uuid> = movies
            .into_iter()
            .filter(|id| tmdb.contains_key(id))
            .collect();
        self.split_each(&ids, progress).await
    }

    async fn merge_episodes(
        &self,
        progress: Option<MergeProgress<'_>>,
    ) -> Result<(), ServiceError> {
        self.ensure_enabled().await?;
        let _bulk_run = self.bulk_run.lock().await;
        tracing::info!("merge versions: scanning for repeated episodes");

        // The provider-id maps the merge key consults, in precedence order.
        let mut provider_maps: Vec<(&str, HashMap<Uuid, String>)> = Vec::new();
        for provider in ["Tvdb", "Tmdb", "Imdb"] {
            provider_maps.push((
                provider,
                self.items
                    .get_items_with_provider_id(provider)
                    .await?
                    .into_iter()
                    .collect(),
            ));
        }

        // The (case-insensitive) merge key per episode — the upstream 12.0 key
        // scoped to the series row (see `episode_merge_key`).
        let episodes = self
            .eligible_items(BaseItemKind::Episode, |ep| {
                let id = Uuid::parse_str(&ep.id).ok()?;
                let key = episode_merge_key(ep, |provider| {
                    provider_maps
                        .iter()
                        .find(|(name, _)| *name == provider)
                        .and_then(|(_, map)| map.get(&id).cloned())
                });
                Some(EligibleEpisode {
                    id,
                    key: key.to_lowercase(),
                    primary_version_id: ep
                        .primary_version_id
                        .as_deref()
                        .and_then(|p| Uuid::parse_str(p).ok()),
                })
            })
            .await?;
        let key_of: HashMap<Uuid, &str> =
            episodes.iter().map(|ep| (ep.id, ep.key.as_str())).collect();

        // Self-heal before grouping: unlink any alternate whose key no longer
        // matches its primary's (e.g. groups created by the old name-scoped
        // key, which merged episodes across the series rows of two libraries).
        // Without this pass those links never converge — `expand_group`
        // re-accretes them into every new group, and a fully-linked stale
        // group has nothing left to merge, so it is never revisited.
        let mut healed = 0usize;
        for ep in &episodes {
            let Some(pid) = ep.primary_version_id else {
                continue;
            };
            if let (Some(key), Some(primary_key)) = (key_of.get(&ep.id), key_of.get(&pid))
                && key != primary_key
            {
                self.persistence.set_primary_version_id(ep.id, None).await?;
                healed += 1;
            }
        }
        if healed > 0 {
            tracing::info!(
                healed,
                "merge versions: unlinked episode versions whose merge key no longer matches"
            );
        }

        let mut groups: HashMap<&str, Vec<Uuid>> = HashMap::new();
        for ep in &episodes {
            if let Some(&key) = key_of.get(&ep.id) {
                groups.entry(key).or_default().push(ep.id);
            }
        }
        let duplicates: Vec<Vec<Uuid>> = groups.into_values().filter(|ids| ids.len() > 1).collect();
        tracing::info!(
            episodes = episodes.len(),
            duplicate_groups = duplicates.len(),
            "merge versions: episode scan"
        );

        for (index, ids) in duplicates.iter().enumerate() {
            report(progress, percent(index, duplicates.len()));
            self.merge_group(ids, None).await?;
        }
        report(progress, 100.0);
        Ok(())
    }

    async fn split_episodes(
        &self,
        progress: Option<MergeProgress<'_>>,
    ) -> Result<(), ServiceError> {
        self.ensure_enabled().await?;
        let _bulk_run = self.bulk_run.lock().await;
        tracing::info!("merge versions: splitting all episodes");
        let ids = self
            .eligible_items(BaseItemKind::Episode, |ep| Uuid::parse_str(&ep.id).ok())
            .await?;
        self.split_each(&ids, progress).await
    }
}

/// Reports `pct` to the progress sink, if any.
fn report(progress: Option<MergeProgress<'_>>, pct: f64) {
    if let Some(p) = progress {
        p(pct);
    }
}

/// The upstream per-item progress percentage (`current / count * 100`).
#[allow(clippy::cast_precision_loss)]
fn percent(index: usize, total: usize) -> f64 {
    100.0 * (index + 1) as f64 / total.max(1) as f64
}

/// The upstream 12.0 `GetEpisodeMergeKey`: the first non-blank provider id
/// (`Tvdb` → `Tmdb` → `Imdb`), else season/episode numbers, else title
/// fields and — unlike upstream — the file name's version key (its air date,
/// or its season and episode numbers), or the file name when it has neither.
/// The caller lowercases the key (`StringComparer.OrdinalIgnoreCase`).
fn episode_merge_key(ep: &BaseItemEntity, provider_id: impl Fn(&str) -> Option<String>) -> String {
    // Every branch is scoped to the series *identity* (presentation key), not
    // the series name — a deliberate divergence from upstream, which groups by
    // name. Two libraries holding the same show produce two series rows with
    // the same name, and a name-scoped key merged episodes across them: the
    // group's primary can live in only one of the two series, so the other
    // series showed missing episodes and undercounted seasons, while players
    // offered every library's copy as a "version". Scoping to the series row
    // keeps merging within one library's series, where a version list of the
    // same series' releases is what the user expects.
    let series = ep
        .series_presentation_unique_key
        .as_deref()
        .or(ep.series_id.as_deref())
        .or(ep.series_name.as_deref())
        .unwrap_or_default();
    for provider in ["Tvdb", "Tmdb", "Imdb"] {
        if let Some(value) = provider_id(provider)
            && !value.trim().is_empty()
        {
            return format!("{series}|provider:{provider}:{value}");
        }
    }
    if let (Some(parent), Some(index)) = (ep.parent_index_number, ep.index_number) {
        // `IndexNumberEnd` lives in the `Data` blob; a null renders as
        // nothing, as in the C# interpolation.
        let end = ferrofin_db::item_data::read_data_i32(
            &ferrofin_db::item_data::parse_data(ep.data.as_deref()),
            "IndexNumberEnd",
        )
        .map_or_default(|end| end.to_string());
        return format!("{series}|number:{parent}:{index}:{end}");
    }
    // The title fallback also carries the file name's version key — a second
    // deliberate divergence. Upstream keys it on (series, season, name, year)
    // alone, and for an episode named by air date (`Show - 2023-12-16 -
    // Guest.ts`) none of those tell two airings apart: Jellyfin clears its
    // `IndexNumber` (`LibraryManager.FillMissingEpisodeNumbersFromPath`,
    // `IsByDate`), its name is the series' and its year the series' or the
    // season's, so every airing in a season shares one key and the bulk task
    // hid all but one behind it as "versions". The key is the one the core
    // resolver groups episode files by (`VideoListResolver.GetEpisodeVersionKey`:
    // `D{yyyyMMdd}`, or `S{n}E{n}` when the name has both numbers but the row
    // does not), so two copies of one airing still merge and two airings no
    // longer do. It is read from the file name, not the stored
    // `PremiereDate`: that has several writers (the scan's UTC midnight, an
    // adopted Jellyfin row's server-local midnight, an NFO), so it can put two
    // airings on one day or one airing on two.
    //
    // A file name with no such key carries the file name without its
    // extension, a third divergence: the resolver's name cuts everything after
    // a year or release clutter, so `Show (1975) - Guest A.ts` and `Show (1975)
    // - Christmas Special.ts` are both "Show", 1975, and upstream's key would
    // merge them. Two copies with one such name in different folders still
    // share a key (the caller lowercases it). Only a row with no path or no
    // file name keeps the upstream key unchanged.
    let key = format!(
        "{series}|title:{}:{}:{}",
        ep.season_name.as_deref().unwrap_or_default(),
        ep.name.as_deref().unwrap_or_default(),
        ep.production_year.map_or_default(|y| y.to_string())
    );
    let Some(path) = ep.path.as_deref() else {
        return key;
    };
    match VideoListResolver::new(NamingOptions::shared()).episode_version_key(path) {
        Some(version) => format!("{key}:{version}"),
        None => match Path::new(path).file_stem().and_then(|stem| stem.to_str()) {
            Some(stem) => format!("{key}:file:{stem}"),
            None => key,
        },
    }
}

/// Whether `item` is an owned row that is no extra — a stacked part or a
/// local alternate version, which belongs to its owner's file group. The
/// general item query keeps these out (`BaseItemRepository.TranslateQuery`:
/// `OwnerId == null || ExtraType != null`), so upstream never merges or
/// splits one.
fn is_owned_version(item: &BaseItemEntity) -> bool {
    item.owner_id.is_some() && item.extra_type.is_none()
}

/// Whether `path` sits under any of the excluded locations — the upstream
/// `IsInExcludedLibrary` (`LocationsExcluded.Any(s => ContainsSubPath(s, path))`).
fn in_excluded_location(excluded: &[String], path: Option<&str>) -> bool {
    path.is_some_and(|p| excluded.iter().any(|loc| contains_sub_path(loc, p)))
}

/// Whether an item's parent folder lies outside every virtual-folder location —
/// the upstream `IsInInactiveLibrary` (movies only). An item with no path (or
/// no parent) is treated as active, matching the C# null checks.
fn in_inactive_library(folders: &[VirtualFolderInfo], path: Option<&str>) -> bool {
    let Some(parent) = path
        .map(Path::new)
        .and_then(Path::parent)
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
    else {
        return false;
    };
    !folders
        .iter()
        .flat_map(|folder| &folder.locations)
        .any(|loc| loc.eq_ignore_ascii_case(&parent) || contains_sub_path(loc, &parent))
}

/// C# `IFileSystem.ContainsSubPath`: `path` lies strictly inside `parent`
/// (case-insensitive, separator-boundary-aware — `/a/b` contains `/a/b/c` but
/// not `/a/bc`).
fn contains_sub_path(parent: &str, path: &str) -> bool {
    let parent = parent.trim_end_matches(['/', '\\']);
    if parent.is_empty() {
        return false;
    }
    let parent = parent.to_lowercase();
    let path = path.to_lowercase();
    path.len() > parent.len()
        && path.starts_with(parent.as_str())
        && matches!(path.as_bytes()[parent.len()], b'/' | b'\\')
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrofin_core::{
        FerrofinItemCountService, FerrofinItemPersistenceService, FerrofinItemRepository,
        FerrofinLibraryManager, FerrofinPeopleRepository,
    };
    use ferrofin_db::Database;
    use ferrofin_db::store::{guid_to_db, opt_guid_to_db};
    use ferrofin_model::updates::{PackageInfo, RepositoryInfo};
    use ferrofin_traits::plugins::PluginImage;

    // ---- fakes -------------------------------------------------------------

    /// A plugin manager whose Merge Versions plugin has the given enabled flag
    /// and configuration.
    struct FakePlugins {
        enabled: bool,
        config: Vec<u8>,
    }

    impl FakePlugins {
        fn enabled_with(config: &str) -> Arc<dyn PluginManager> {
            Arc::new(Self {
                enabled: true,
                config: config.as_bytes().to_vec(),
            })
        }
        fn enabled() -> Arc<dyn PluginManager> {
            Self::enabled_with("{}")
        }
        fn disabled() -> Arc<dyn PluginManager> {
            Arc::new(Self {
                enabled: false,
                config: b"{}".to_vec(),
            })
        }
    }

    #[async_trait]
    impl PluginManager for FakePlugins {
        async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
            Ok(Some(PluginDescriptor {
                id,
                enabled: self.enabled,
                ..PluginDescriptor::default()
            }))
        }
        async fn enable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn disable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn remove_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_plugin_configuration(&self, _id: Uuid) -> Result<Vec<u8>, ServiceError> {
            Ok(self.config.clone())
        }
        async fn set_plugin_configuration(
            &self,
            _id: Uuid,
            _config: Vec<u8>,
        ) -> Result<(), ServiceError> {
            Ok(())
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
            Ok(())
        }
        async fn list_packages(&self) -> Result<Vec<PackageInfo>, ServiceError> {
            Ok(Vec::new())
        }
    }

    /// A virtual-folder manager exposing a fixed set of library locations.
    ///
    /// Every merge and split lists the folders, so the listing doubles as a
    /// probe of how many operations run at once: each one is held open for
    /// `hold`, and the most seen together is kept.
    #[derive(Default)]
    struct FakeVirtualFolders {
        locations: Vec<String>,
        hold: std::time::Duration,
        listing_now: std::sync::atomic::AtomicUsize,
        most_at_once: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl VirtualFolderManager for FakeVirtualFolders {
        async fn get_virtual_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.listing_now.fetch_add(1, SeqCst) + 1;
            self.most_at_once.fetch_max(now, SeqCst);
            tokio::time::sleep(self.hold).await;
            self.listing_now.fetch_sub(1, SeqCst);
            Ok(vec![VirtualFolderInfo {
                locations: self.locations.clone(),
                ..VirtualFolderInfo::default()
            }])
        }
        async fn add_virtual_folder(
            &self,
            _name: &str,
            _collection_type: Option<ferrofin_model::entities::CollectionTypeOptions>,
            _options: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<Option<uuid::Uuid>, ServiceError> {
            unimplemented!()
        }
        async fn remove_virtual_folder(&self, _name: &str) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn rename_virtual_folder(
            &self,
            _name: &str,
            _new_name: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn add_media_path(
            &self,
            _virtual_folder_name: &str,
            _path_info: &ferrofin_model::configuration::MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn update_media_path(
            &self,
            _virtual_folder_name: &str,
            _path_info: &ferrofin_model::configuration::MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn remove_media_path(
            &self,
            _virtual_folder_name: &str,
            _path: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn update_library_options(
            &self,
            _virtual_folder_name: &str,
            _options: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
    }

    // ---- harness -----------------------------------------------------------

    async fn test_db() -> Database {
        let db = Database::connect_in_memory().await.expect("connect");
        db.run_migrations().await.expect("migrations");
        db
    }

    fn service_over(
        db: &Database,
        plugins: Arc<dyn PluginManager>,
        locations: Vec<String>,
    ) -> MergeVersionsService {
        service_with_folders(
            db,
            plugins,
            Arc::new(FakeVirtualFolders {
                locations,
                ..FakeVirtualFolders::default()
            }),
        )
    }

    fn service_with_folders(
        db: &Database,
        plugins: Arc<dyn PluginManager>,
        folders: Arc<FakeVirtualFolders>,
    ) -> MergeVersionsService {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let items = Arc::new(FerrofinItemRepository::new(db.clone(), lookup));
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let library = Arc::new(FerrofinLibraryManager::new(
            items.clone(),
            Arc::new(FerrofinItemCountService::new(db.clone())),
            persistence.clone(),
            Arc::new(FerrofinPeopleRepository::new(db.clone())),
        ));
        MergeVersionsService::new(items, persistence, library, folders, plugins)
    }

    /// An enabled service whose reads go through
    /// [`OnePageAtATime`](crate::library_pages::tests::OnePageAtATime): a
    /// walk that reads more than a page of rows at once fails.
    fn paged_service(db: &Database) -> MergeVersionsService {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let items: Arc<dyn ItemRepository> =
            Arc::new(crate::library_pages::tests::OnePageAtATime::new(Arc::new(
                FerrofinItemRepository::new(db.clone(), lookup),
            )));
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let library = Arc::new(FerrofinLibraryManager::new(
            items.clone(),
            Arc::new(FerrofinItemCountService::new(db.clone())),
            persistence.clone(),
            Arc::new(FerrofinPeopleRepository::new(db.clone())),
        ));
        MergeVersionsService::new(
            items,
            persistence,
            library,
            Arc::new(FakeVirtualFolders::default()),
            FakePlugins::enabled(),
        )
    }

    fn stored_type(kind: BaseItemKind) -> &'static str {
        ferrofin_core::item_type_lookup::stored_type_name(kind).expect("stored type name")
    }

    /// Persists a minimal item row of the given kind (via the real persistence
    /// service — no raw SQL outside the repository boundary), its id in the
    /// production `guid_to_db` casing that the by-id reads bind.
    async fn seed(db: &Database, id: Uuid, kind: BaseItemKind, path: Option<&str>, width: i64) {
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[BaseItemEntity {
                id: guid_to_db(id),
                type_: stored_type(kind).to_owned(),
                path: path.map(str::to_owned),
                width: Some(width),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("seed item");
    }

    /// Attaches a `(ProviderId, ProviderValue)` external id to an item.
    async fn set_provider_id(db: &Database, id: Uuid, key: &str, value: &str) {
        FerrofinItemPersistenceService::new(db.clone())
            .save_provider_id(id, key, value)
            .await
            .expect("set provider id");
    }

    /// Sets the episode-grouping columns the merge key reads (read-modify-write
    /// through the repository + persistence seams).
    async fn set_episode_fields(
        db: &Database,
        id: Uuid,
        series: &str,
        season: &str,
        name: &str,
        numbers: Option<(i64, i64)>,
        year: i64,
    ) {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let mut item = FerrofinItemRepository::new(db.clone(), lookup)
            .retrieve_item(id)
            .await
            .expect("read")
            .expect("row");
        item.series_name = Some(series.to_owned());
        item.season_name = Some(season.to_owned());
        item.name = Some(name.to_owned());
        item.parent_index_number = numbers.map(|(p, _)| p);
        item.index_number = numbers.map(|(_, i)| i);
        item.production_year = Some(year);
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[item])
            .await
            .expect("set episode fields");
    }

    async fn primary_of(db: &Database, service: &MergeVersionsService, id: Uuid) -> Option<String> {
        let _ = db;
        service
            .items
            .retrieve_item(id)
            .await
            .expect("read")
            .expect("row")
            .primary_version_id
    }

    // ---- extension surface -------------------------------------------------

    #[test]
    fn extension_default_config_round_trips() {
        let bytes = MergeVersionsExtension.default_config();
        let config: MergeVersionsConfig = serde_json::from_slice(&bytes).expect("valid JSON");
        assert!(
            config.locations_excluded.is_empty(),
            "{:?}",
            config.locations_excluded
        );
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON");
        assert!(
            v["LocationsExcluded"].as_array().expect("array").is_empty(),
            "config must serialize PascalCase for the settings page"
        );
    }

    #[test]
    fn descriptor_uses_the_upstream_guid() {
        let d = MergeVersionsExtension.descriptor();
        assert_eq!(
            d.id.to_string(),
            "f21bbed8-3a97-4d8b-88b2-48aaa65427cb",
            "the settings page hardcodes this GUID"
        );
        assert_eq!(d.name, "Merge Versions");
    }

    #[test]
    fn config_page_is_the_vendored_upstream_page() {
        let pages = MergeVersionsExtension.config_pages();
        assert_eq!(pages.len(), 1);
        let html = String::from_utf8(pages[0].bytes.clone()).expect("utf8");
        assert!(html.contains("f21bbed8-3a97-4d8b-88b2-48aaa65427cb"));
        assert!(html.contains("MergeVersions/MergeMovies"));
    }

    // ---- pure helpers ------------------------------------------------------

    #[test]
    fn contains_sub_path_is_boundary_aware_and_case_insensitive() {
        assert!(contains_sub_path("/a/b", "/a/b/c.mkv"));
        assert!(contains_sub_path("/a/b/", "/a/b/c.mkv"));
        assert!(contains_sub_path("/A/B", "/a/b/c.mkv"));
        assert!(!contains_sub_path("/a/b", "/a/bc/c.mkv"));
        assert!(!contains_sub_path("/a/b", "/a/b"));
        assert!(!contains_sub_path("", "/a/b"));
    }

    fn episode(
        series: &str,
        season: &str,
        name: &str,
        numbers: Option<(i64, i64)>,
    ) -> BaseItemEntity {
        BaseItemEntity {
            series_name: Some(series.to_owned()),
            season_name: Some(season.to_owned()),
            name: Some(name.to_owned()),
            parent_index_number: numbers.map(|(p, _)| p),
            index_number: numbers.map(|(_, i)| i),
            production_year: Some(2020),
            ..BaseItemEntity::default()
        }
    }

    #[test]
    fn episode_merge_key_prefers_provider_ids_in_order() {
        let ep = episode("Show", "Season 1", "Pilot", Some((1, 1)));
        // Tvdb outranks Tmdb outranks Imdb.
        let key = episode_merge_key(&ep, |p| match p {
            "Tvdb" => Some("111".to_owned()),
            "Tmdb" => Some("222".to_owned()),
            _ => None,
        });
        assert_eq!(key, "Show|provider:Tvdb:111");
        let key = episode_merge_key(&ep, |p| (p == "Imdb").then(|| "tt1".to_owned()));
        assert_eq!(key, "Show|provider:Imdb:tt1");
        // A blank provider id falls through to the next source.
        let key = episode_merge_key(&ep, |p| match p {
            "Tvdb" => Some("  ".to_owned()),
            "Tmdb" => Some("222".to_owned()),
            _ => None,
        });
        assert_eq!(key, "Show|provider:Tmdb:222");
    }

    #[test]
    fn episode_merge_key_falls_back_to_numbers_then_title() {
        let ep = episode("Show", "Season 1", "Pilot", Some((1, 2)));
        assert_eq!(episode_merge_key(&ep, |_| None), "Show|number:1:2:");
        // A multi-episode file's range end is the last component, as the C#
        // renders `IndexNumberEnd`: a double episode is not a version of
        // its first half.
        let double = BaseItemEntity {
            data: Some(r#"{"IndexNumberEnd":3,"Container":"mkv"}"#.to_owned()),
            ..ep
        };
        assert_eq!(episode_merge_key(&double, |_| None), "Show|number:1:2:3");
        let ep = episode("Show", "Season 1", "Pilot", None);
        assert_eq!(
            episode_merge_key(&ep, |_| None),
            "Show|title:Season 1:Pilot:2020"
        );
    }

    /// The title fallback tells date-named airings apart by the date in the
    /// file name — the core resolver's version key, `D{yyyyMMdd}` — never by
    /// the stored `PremiereDate`, which has several writers: the scan's UTC
    /// midnight, an adopted Jellyfin row's server-local midnight, an NFO.
    #[test]
    fn episode_merge_key_keys_dated_airings_on_the_file_name() {
        let aired = |file: &str, stored: &str| BaseItemEntity {
            path: Some(format!("/tv/Show (1975)/Season 49/{file}")),
            premiere_date: Some(stored.parse().expect("date")),
            ..episode("Show", "Season 49", "Show", None)
        };
        // Adopted rows from a London server around the March clock change:
        // Sunday's local midnight is 00:00Z, Monday's is 23:00Z on Sunday.
        let sunday = aired(
            "Show (1975) - 2024-03-31 06 00 00 - Guest A.ts",
            "2024-03-31T00:00:00Z",
        );
        let monday = aired(
            "Show (1975) - 2024-04-01 06 00 00 - Guest B.ts",
            "2024-03-31T23:00:00Z",
        );
        assert_ne!(
            episode_merge_key(&sunday, |_| None),
            episode_merge_key(&monday, |_| None)
        );
        assert_eq!(
            episode_merge_key(&sunday, |_| None),
            "Show|title:Season 49:Show:2020:D20240331"
        );
        // A copy of Sunday's airing in another folder, stored a day earlier
        // (Jellyfin's local midnight on a server ahead of UTC): one key.
        let copy = aired(
            "HD/Show (1975) - 2024-03-31 06 00 00 - Guest A.mkv",
            "2024-03-30T23:00:00Z",
        );
        assert_eq!(
            episode_merge_key(&sunday, |_| None),
            episode_merge_key(&copy, |_| None)
        );
        // A provider id still outranks the date.
        let tvdb = |p: &str| (p == "Tvdb").then(|| "6008035".to_owned());
        assert_eq!(
            episode_merge_key(&sunday, tvdb),
            episode_merge_key(&monday, tvdb)
        );
        // A row with no numbers whose file name has both carries them, as the
        // core resolver keys it: two different episodes stay apart.
        let numbered = BaseItemEntity {
            path: Some("/tv/Show/Season 1/Show - S01E02 - Pilot.mkv".to_owned()),
            ..episode("Show", "Season 1", "Pilot", None)
        };
        assert_eq!(
            episode_merge_key(&numbered, |_| None),
            "Show|title:Season 1:Pilot:2020:S1E2"
        );
        // No date in the file name: the file name, whatever is stored.
        let pilot = BaseItemEntity {
            path: Some("/tv/Show/Season 1/Pilot.mkv".to_owned()),
            premiere_date: Some("2020-01-05T00:00:00Z".parse().expect("date")),
            ..episode("Show", "Season 1", "Pilot", None)
        };
        assert_eq!(
            episode_merge_key(&pilot, |_| None),
            "Show|title:Season 1:Pilot:2020:file:Pilot"
        );
    }

    /// With no date and no numbers in the file name, the title fallback
    /// carries the file name: two files the resolver names alike ("Show",
    /// 1975, cut at the year) get two keys, two copies of one file name in
    /// different folders one. A row with no path keeps the plugin's key.
    #[test]
    fn episode_merge_key_keys_undated_titles_on_the_file_name() {
        let at = |file: &str| BaseItemEntity {
            path: Some(format!("/tv/Show (1975)/Season 49/{file}")),
            ..episode("Show", "Season 49", "Show", None)
        };
        let guest = at("Show (1975) - Guest A.ts");
        assert_ne!(
            episode_merge_key(&guest, |_| None),
            episode_merge_key(&at("Show (1975) - Christmas Special.ts"), |_| None)
        );
        assert_eq!(
            episode_merge_key(&guest, |_| None),
            "Show|title:Season 49:Show:2020:file:Show (1975) - Guest A"
        );
        assert_eq!(
            episode_merge_key(&guest, |_| None),
            episode_merge_key(&at("SD/Show (1975) - Guest A.mkv"), |_| None)
        );
        let pathless = episode("Show", "Season 49", "Show", None);
        assert_eq!(
            episode_merge_key(&pathless, |_| None),
            "Show|title:Season 49:Show:2020"
        );
        let nameless = BaseItemEntity {
            path: Some("/".to_owned()),
            ..episode("Show", "Season 49", "Show", None)
        };
        assert_eq!(
            episode_merge_key(&nameless, |_| None),
            "Show|title:Season 49:Show:2020"
        );
    }

    // Same show name + numbers in two different series rows (a show present in
    // two libraries) must produce different keys — the series identity, not
    // its name, scopes the group. The series presentation key outranks the
    // name in every branch, including the provider one.
    #[test]
    fn episode_merge_key_scopes_to_the_series_row() {
        let mut hot = episode("Show", "Season 1", "Pilot", Some((1, 1)));
        hot.series_presentation_unique_key = Some("hotkey".to_owned());
        let mut cold = episode("Show", "Season 1", "Pilot", Some((1, 1)));
        cold.series_presentation_unique_key = Some("coldkey".to_owned());
        assert_ne!(
            episode_merge_key(&hot, |_| None),
            episode_merge_key(&cold, |_| None)
        );
        // Even a shared Tvdb episode id must not merge across series rows.
        let tvdb = |p: &str| (p == "Tvdb").then(|| "999".to_owned());
        assert_ne!(
            episode_merge_key(&hot, tvdb),
            episode_merge_key(&cold, tvdb)
        );
        assert_eq!(episode_merge_key(&hot, tvdb), "hotkey|provider:Tvdb:999");
    }

    #[test]
    fn inactive_library_checks_the_parent_folder() {
        let folders = vec![VirtualFolderInfo {
            locations: vec!["/media/movies".to_owned()],
            ..VirtualFolderInfo::default()
        }];
        // Parent under (or equal to) a library location → active.
        assert!(!in_inactive_library(
            &folders,
            Some("/media/movies/Film/f.mkv")
        ));
        assert!(!in_inactive_library(&folders, Some("/media/movies/f.mkv")));
        // Parent outside every location → inactive.
        assert!(in_inactive_library(&folders, Some("/other/Film/f.mkv")));
        // No path → treated as active (the C# null check).
        assert!(!in_inactive_library(&folders, None));
    }

    // ---- service over a real database --------------------------------------

    /// An in-memory sink for a scoped `fmt` subscriber.
    #[derive(Clone, Default)]
    struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("logs").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn merge_movies_groups_by_tmdb() {
        let db = test_db().await;
        let a = Uuid::from_u128(0x4a1);
        let b = Uuid::from_u128(0x4b2);
        let lonely = Uuid::from_u128(0x4c3);
        let no_id = Uuid::from_u128(0x4d4);
        seed(&db, a, BaseItemKind::Movie, None, 1920).await;
        seed(&db, b, BaseItemKind::Movie, None, 640).await;
        seed(&db, lonely, BaseItemKind::Movie, None, 640).await;
        seed(&db, no_id, BaseItemKind::Movie, None, 640).await;
        set_provider_id(&db, a, "Tmdb", "603").await;
        set_provider_id(&db, b, "Tmdb", "603").await;
        set_provider_id(&db, lonely, "Tmdb", "604").await;
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());

        // gl-275: the run's info lines are its own, never one per group.
        let logs = Logs::default();
        {
            let writer = logs.clone();
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(move || writer.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::INFO)
                    .finish(),
            );
            svc.merge_movies(None).await.expect("merge movies");
        }
        let text = String::from_utf8_lossy(&logs.0.lock().expect("logs")).into_owned();
        assert!(!text.contains("merged alternate versions"), "{text}");
        assert!(
            text.contains("merge versions: movie scan movies=4 duplicate_groups=1"),
            "{text}"
        );

        // a (widest) is the primary; b links to it; the rest are untouched.
        assert_eq!(primary_of(&db, &svc, a).await, None);
        assert_eq!(
            primary_of(&db, &svc, b).await.as_deref(),
            Some(guid_to_db(a).as_str())
        );
        assert_eq!(primary_of(&db, &svc, lonely).await, None);
        assert_eq!(primary_of(&db, &svc, no_id).await, None);
    }

    /// gl-72: the bulk merges and splits rewrite version links across the
    /// whole library, so two of them must never interleave: whatever starts
    /// them (the four routes, the two daily tasks), they run one at a time.
    ///
    /// The probe is the folder listing every operation makes while it holds
    /// the lock (`eligible_items`); an operation that stopped listing folders
    /// would no longer be observed here.
    #[tokio::test]
    async fn bulk_merges_and_splits_never_run_at_once() {
        let db = test_db().await;
        let (a, b) = (Uuid::from_u128(0x491), Uuid::from_u128(0x492));
        seed(&db, a, BaseItemKind::Movie, None, 1920).await;
        seed(&db, b, BaseItemKind::Movie, None, 640).await;
        set_provider_id(&db, a, "Tmdb", "603").await;
        set_provider_id(&db, b, "Tmdb", "603").await;
        let folders = Arc::new(FakeVirtualFolders {
            hold: std::time::Duration::from_millis(20),
            ..FakeVirtualFolders::default()
        });
        let svc = service_with_folders(&db, FakePlugins::enabled(), Arc::clone(&folders));

        let (merge, split, merge_episodes, split_episodes) = tokio::join!(
            svc.merge_movies(None),
            svc.split_movies(None),
            svc.merge_episodes(None),
            svc.split_episodes(None),
        );
        for result in [merge, split, merge_episodes, split_episodes] {
            result.expect("bulk operation");
        }
        assert_eq!(
            folders
                .most_at_once
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    /// The plugin puts 3D and disc (non-`VideoFile`) videos after plain
    /// files before it compares widths (`MergeVersionsManager.cs:199-202`).
    #[tokio::test]
    async fn merge_movies_demotes_3d_and_disc_copies_below_a_plain_file() {
        let db = test_db().await;
        let three_d = Uuid::from_u128(0x41a);
        let disc = Uuid::from_u128(0x41b);
        let plain = Uuid::from_u128(0x41c);
        for (id, width, data) in [
            (three_d, 3840, r#"{"Video3DFormat":"HalfSideBySide"}"#),
            (disc, 1920, r#"{"VideoType":"BluRay"}"#),
            (plain, 1280, "{}"),
        ] {
            FerrofinItemPersistenceService::new(db.clone())
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(id),
                    type_: stored_type(BaseItemKind::Movie).to_owned(),
                    width: Some(width),
                    data: Some(data.to_owned()),
                    ..BaseItemEntity::default()
                }])
                .await
                .expect("seed item");
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());

        svc.merge_movies(None).await.expect("merge movies");

        assert_eq!(primary_of(&db, &svc, plain).await, None);
        for id in [three_d, disc] {
            assert_eq!(
                primary_of(&db, &svc, id).await.as_deref(),
                Some(guid_to_db(plain).as_str()),
                "the wider 3D or disc copy is an alternate of the plain file"
            );
        }
    }

    /// Seeds a movie owned by `library` (`TopParentId`).
    async fn seed_in_library(
        db: &Database,
        id: Uuid,
        library: Uuid,
        path: Option<&str>,
        width: i64,
    ) {
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[BaseItemEntity {
                id: guid_to_db(id),
                type_: stored_type(BaseItemKind::Movie).to_owned(),
                path: path.map(str::to_owned),
                width: Some(width),
                top_parent_id: Some(guid_to_db(library)),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("seed item");
    }

    #[tokio::test]
    async fn merge_movies_never_crosses_a_library_boundary() {
        let db = test_db().await;
        let cold = Uuid::from_u128(0xc01d);
        let hot = Uuid::from_u128(0x8047);
        // The same movie in two libraries, plus a genuine duplicate inside the
        // hot one — and a stale cross-library link from before the scoping.
        let cold_movie = Uuid::from_u128(0x4a1);
        let hot_movie = Uuid::from_u128(0x4b2);
        let hot_dupe = Uuid::from_u128(0x4c3);
        // A cross-library pair carrying no Tmdb id: outside the set this task
        // merges, so also outside the set it unlinks.
        let cold_untracked = Uuid::from_u128(0x4d4);
        let hot_untracked = Uuid::from_u128(0x4e5);
        seed_in_library(&db, cold_movie, cold, None, 3840).await;
        seed_in_library(&db, hot_movie, hot, None, 1920).await;
        seed_in_library(&db, hot_dupe, hot, None, 640).await;
        seed_in_library(&db, cold_untracked, cold, None, 3840).await;
        seed_in_library(&db, hot_untracked, hot, None, 1920).await;
        for id in [cold_movie, hot_movie, hot_dupe] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        svc.persistence
            .set_primary_version_id(hot_untracked, Some(cold_untracked))
            .await
            .expect("untracked link");
        svc.merge_group(&[cold_movie, hot_movie], None)
            .await
            .expect("stale cross-library merge");
        assert_eq!(
            primary_of(&db, &svc, hot_movie).await.as_deref(),
            Some(guid_to_db(cold_movie).as_str())
        );

        svc.merge_movies(None).await.expect("merge movies");

        // The stale link is healed and the hot copy stays visible; the two
        // hot-library copies merge with each other.
        assert_eq!(primary_of(&db, &svc, cold_movie).await, None);
        assert_eq!(primary_of(&db, &svc, hot_movie).await, None);
        assert_eq!(
            primary_of(&db, &svc, hot_dupe).await.as_deref(),
            Some(guid_to_db(hot_movie).as_str())
        );
        assert_eq!(
            primary_of(&db, &svc, hot_untracked).await.as_deref(),
            Some(guid_to_db(cold_untracked).as_str())
        );
    }

    #[tokio::test]
    async fn merge_movies_heals_and_regroups_in_one_run() {
        let db = test_db().await;
        let cold = Uuid::from_u128(0xc01d);
        let hot = Uuid::from_u128(0x8047);
        // Every hot copy is already an alternate of the cold one, so the
        // pre-heal duplicate filter sees no unmerged member: without counting
        // the just-healed items as unmerged, the hot pair would sit out until
        // the next daily run.
        let cold_movie = Uuid::from_u128(0x4d1);
        let hot_a = Uuid::from_u128(0x4e2);
        let hot_b = Uuid::from_u128(0x4f3);
        seed_in_library(&db, cold_movie, cold, None, 3840).await;
        seed_in_library(&db, hot_a, hot, None, 1920).await;
        seed_in_library(&db, hot_b, hot, None, 640).await;
        for id in [cold_movie, hot_a, hot_b] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        for id in [hot_a, hot_b] {
            svc.persistence
                .set_primary_version_id(id, Some(cold_movie))
                .await
                .expect("stale link");
        }

        svc.merge_movies(None).await.expect("merge movies");

        assert_eq!(primary_of(&db, &svc, cold_movie).await, None);
        assert_eq!(primary_of(&db, &svc, hot_a).await, None);
        assert_eq!(
            primary_of(&db, &svc, hot_b).await.as_deref(),
            Some(guid_to_db(hot_a).as_str())
        );
    }

    #[tokio::test]
    async fn merge_movies_unlinks_partners_outside_the_scanned_set() {
        let db = test_db().await;
        let cold = Uuid::from_u128(0xc01d);
        let hot = Uuid::from_u128(0x8047);
        // The cold library is excluded from the scan, so its rows never reach
        // the grouping pass — but the stale pointers in both directions still
        // drag them into the hot group through `expand_group`.
        let cold_primary = Uuid::from_u128(0x501);
        let cold_alt = Uuid::from_u128(0x502);
        let hot_a = Uuid::from_u128(0x503);
        let hot_b = Uuid::from_u128(0x504);
        // A second film with only one hot copy: no duplicate group forms, so
        // nothing but the heal can ever free it.
        let cold_solo = Uuid::from_u128(0x505);
        let hot_solo = Uuid::from_u128(0x506);
        // A purely intra-cold link that expansion only walks *through*.
        let cold_chain = Uuid::from_u128(0x507);
        seed_in_library(&db, cold_primary, cold, Some("/media/cold/a.mkv"), 3840).await;
        seed_in_library(&db, cold_alt, cold, Some("/media/cold/b.mkv"), 2160).await;
        seed_in_library(&db, hot_a, hot, Some("/media/hot/a.mkv"), 1920).await;
        seed_in_library(&db, hot_b, hot, Some("/media/hot/b.mkv"), 640).await;
        seed_in_library(&db, cold_solo, cold, Some("/media/cold/c.mkv"), 3840).await;
        seed_in_library(&db, hot_solo, hot, Some("/media/hot/c.mkv"), 1920).await;
        seed_in_library(&db, cold_chain, cold, Some("/media/cold/d.mkv"), 1080).await;
        for id in [cold_primary, cold_alt, cold_chain, hot_a, hot_b] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        for id in [cold_solo, hot_solo] {
            set_provider_id(&db, id, "Tmdb", "604").await;
        }
        let svc = service_over(
            &db,
            FakePlugins::enabled_with(r#"{"LocationsExcluded":["/media/cold"]}"#),
            vec!["/media".into()],
        );
        // Upward: a hot copy points at a cold primary. Downward: a cold copy
        // points at a hot one.
        svc.persistence
            .set_primary_version_id(hot_a, Some(cold_primary))
            .await
            .expect("stale link up");
        svc.persistence
            .set_primary_version_id(cold_alt, Some(hot_b))
            .await
            .expect("stale link down");
        svc.persistence
            .set_primary_version_id(hot_solo, Some(cold_solo))
            .await
            .expect("stale link solo");
        svc.persistence
            .set_primary_version_id(cold_chain, Some(cold_alt))
            .await
            .expect("intra-cold link");

        svc.merge_movies(None).await.expect("merge movies");

        // Both cold rows come back free, and the hot pair merges together.
        assert_eq!(primary_of(&db, &svc, cold_primary).await, None);
        assert_eq!(primary_of(&db, &svc, cold_alt).await, None);
        assert_eq!(primary_of(&db, &svc, hot_a).await, None);
        assert_eq!(
            primary_of(&db, &svc, hot_b).await.as_deref(),
            Some(guid_to_db(hot_a).as_str())
        );
        assert_eq!(primary_of(&db, &svc, hot_solo).await, None);
        // The cold library's own group is left alone — this scan cannot
        // repair what it breaks there.
        assert_eq!(
            primary_of(&db, &svc, cold_chain).await.as_deref(),
            Some(guid_to_db(cold_alt).as_str())
        );
    }

    #[tokio::test]
    async fn merge_movies_groups_unscoped_movies_together() {
        let db = test_db().await;
        let hot = Uuid::from_u128(0x8047);
        // Rows with no `TopParentId` belong to no library, so they keep
        // upstream's Tmdb-only grouping among themselves and never join a
        // real library's group.
        let loose_a = Uuid::from_u128(0x511);
        let loose_b = Uuid::from_u128(0x522);
        let hot_movie = Uuid::from_u128(0x5c3);
        seed(&db, loose_a, BaseItemKind::Movie, None, 1920).await;
        seed(&db, loose_b, BaseItemKind::Movie, None, 640).await;
        seed_in_library(&db, hot_movie, hot, None, 3840).await;
        for id in [loose_a, loose_b, hot_movie] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());

        svc.merge_movies(None).await.expect("merge movies");

        assert_eq!(primary_of(&db, &svc, hot_movie).await, None);
        assert_eq!(primary_of(&db, &svc, loose_a).await, None);
        assert_eq!(
            primary_of(&db, &svc, loose_b).await.as_deref(),
            Some(guid_to_db(loose_a).as_str())
        );
    }

    #[tokio::test]
    async fn merge_movies_keeps_an_existing_primary() {
        let db = test_db().await;
        let primary = Uuid::from_u128(0x411);
        let alt = Uuid::from_u128(0x412);
        let wider = Uuid::from_u128(0x413);
        seed(&db, primary, BaseItemKind::Movie, None, 640).await;
        seed(&db, alt, BaseItemKind::Movie, None, 480).await;
        seed(&db, wider, BaseItemKind::Movie, None, 3840).await;
        for id in [primary, alt, wider] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        // Pre-merge primary+alt: primary owns an alternate.
        svc.merge_group(&[primary, alt], None)
            .await
            .expect("pre-merge");
        assert_eq!(
            primary_of(&db, &svc, alt).await.as_deref(),
            Some(guid_to_db(primary).as_str())
        );

        svc.merge_movies(None).await.expect("merge movies");

        // The 12.0 primary probe keeps the established primary even though a
        // wider newcomer joined the group.
        assert_eq!(primary_of(&db, &svc, primary).await, None);
        for id in [alt, wider] {
            assert_eq!(
                primary_of(&db, &svc, id).await.as_deref(),
                Some(guid_to_db(primary).as_str()),
                "{id}"
            );
        }
    }

    /// A local alternate (owned by its primary, as the scan stores it) is
    /// its primary's file group, never a merge member: upstream's movie
    /// query leaves owned rows out. Its primary still counts as a video with
    /// several sources (`MediaSourceCount > 1`), so it heads the merge though
    /// the copy merged into it is wider.
    #[tokio::test]
    async fn merge_movies_leaves_owned_versions_alone() {
        let db = test_db().await;
        let primary = Uuid::from_u128(0x44a);
        let local = Uuid::from_u128(0x44b);
        let copy = Uuid::from_u128(0x44c);
        let lonely = Uuid::from_u128(0x44d);
        let lonely_local = Uuid::from_u128(0x44e);
        seed(&db, primary, BaseItemKind::Movie, None, 1920).await;
        seed(&db, copy, BaseItemKind::Movie, None, 2560).await;
        seed(&db, lonely, BaseItemKind::Movie, None, 1920).await;
        for (id, owner) in [(local, primary), (lonely_local, lonely)] {
            FerrofinItemPersistenceService::new(db.clone())
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(id),
                    type_: stored_type(BaseItemKind::Movie).to_owned(),
                    width: Some(3840),
                    owner_id: Some(guid_to_db(owner)),
                    primary_version_id: Some(guid_to_db(owner)),
                    ..BaseItemEntity::default()
                }])
                .await
                .expect("seed local version");
        }
        set_provider_id(&db, primary, "Tmdb", "603").await;
        set_provider_id(&db, local, "Tmdb", "603").await;
        set_provider_id(&db, copy, "Tmdb", "603").await;
        set_provider_id(&db, lonely, "Tmdb", "604").await;
        set_provider_id(&db, lonely_local, "Tmdb", "604").await;
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());

        svc.merge_movies(None).await.expect("merge movies");

        let points_at = |row: Option<String>| row.and_then(|p| Uuid::parse_str(&p).ok());
        assert_eq!(primary_of(&db, &svc, primary).await, None);
        assert_eq!(points_at(primary_of(&db, &svc, copy).await), Some(primary));
        // The local versions keep their primary; a primary whose only other
        // copy is its own local version has nothing to merge.
        assert_eq!(points_at(primary_of(&db, &svc, local).await), Some(primary));
        assert_eq!(primary_of(&db, &svc, lonely).await, None);
        assert_eq!(
            points_at(primary_of(&db, &svc, lonely_local).await),
            Some(lonely)
        );

        // Splitting every movie splits the merge, not the local versions.
        svc.split_movies(None).await.expect("split movies");
        assert_eq!(primary_of(&db, &svc, copy).await, None);
        assert_eq!(points_at(primary_of(&db, &svc, local).await), Some(primary));
    }

    /// A copy merged onto a version that a scan later grouped as another
    /// video's local version sits two levels below that video: the group
    /// walk reaches the video through the owned version, which stays no
    /// member, from either end.
    #[tokio::test]
    async fn expand_group_walks_through_an_owned_version() {
        let db = test_db().await;
        let (head, local, copy) = (
            Uuid::from_u128(0x45a),
            Uuid::from_u128(0x45b),
            Uuid::from_u128(0x45c),
        );
        seed(&db, head, BaseItemKind::Episode, None, 1920).await;
        for (id, owner, primary) in [(local, Some(head), head), (copy, None, local)] {
            FerrofinItemPersistenceService::new(db.clone())
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(id),
                    type_: stored_type(BaseItemKind::Episode).to_owned(),
                    width: Some(1280),
                    owner_id: opt_guid_to_db(owner),
                    primary_version_id: Some(guid_to_db(primary)),
                    ..BaseItemEntity::default()
                }])
                .await
                .expect("seed version");
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        let row = |id: Uuid| {
            let svc = &svc;
            async move { svc.items.retrieve_item(id).await.unwrap().unwrap() }
        };
        for seed_id in [copy, head] {
            let (group, owners) = svc.expand_group(&[row(seed_id).await]).await.unwrap();
            let mut members: Vec<Uuid> = group
                .keys()
                .map(|id| Uuid::parse_str(id).unwrap())
                .collect();
            members.sort();
            assert_eq!(members, vec![head, copy], "from {seed_id}");
            let owners: Vec<Uuid> = owners
                .iter()
                .map(|id| Uuid::parse_str(id).unwrap())
                .collect();
            assert_eq!(owners, vec![head]);
        }
    }

    #[tokio::test]
    async fn merge_group_regroups_nested_families() {
        let db = test_db().await;
        // Two established pairs: (a1←a2) and (b1←b2). Merging a2+b2 must
        // re-group the whole family under one primary, not nest pointers.
        let a1 = Uuid::from_u128(0x421);
        let a2 = Uuid::from_u128(0x422);
        let b1 = Uuid::from_u128(0x423);
        let b2 = Uuid::from_u128(0x424);
        for (id, w) in [(a1, 1920), (a2, 640), (b1, 1280), (b2, 480)] {
            seed(&db, id, BaseItemKind::Movie, None, w).await;
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        svc.merge_group(&[a1, a2], None).await.expect("group a");
        svc.merge_group(&[b1, b2], None).await.expect("group b");

        svc.merge_group(&[a2, b2], None).await.expect("regroup");

        // One primary; every other member points straight at it.
        let mut primaries = Vec::new();
        for id in [a1, a2, b1, b2] {
            if primary_of(&db, &svc, id).await.is_none() {
                primaries.push(id);
            }
        }
        assert_eq!(primaries.len(), 1, "exactly one primary after regroup");
        let top = guid_to_db(primaries[0]);
        for id in [a1, a2, b1, b2] {
            if id != primaries[0] {
                assert_eq!(
                    primary_of(&db, &svc, id).await.as_deref(),
                    Some(top.as_str()),
                    "{id} must point at the single primary"
                );
            }
        }
    }

    #[tokio::test]
    async fn split_movies_clears_every_group() {
        let db = test_db().await;
        let primary = Uuid::from_u128(0x431);
        let alt = Uuid::from_u128(0x432);
        seed(&db, primary, BaseItemKind::Movie, None, 1920).await;
        seed(&db, alt, BaseItemKind::Movie, None, 640).await;
        for id in [primary, alt] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        svc.merge_movies(None).await.expect("merge");
        assert!(primary_of(&db, &svc, alt).await.is_some());

        svc.split_movies(None).await.expect("split");

        for id in [primary, alt] {
            assert_eq!(primary_of(&db, &svc, id).await, None);
        }
    }

    /// gl-1013: the movie merge and split read the library a page at a time,
    /// and still reach every group: more movies than a page, in Tmdb pairs.
    #[tokio::test]
    async fn movie_merge_and_split_read_the_library_a_page_at_a_time() {
        let db = test_db().await;
        // More rows than a page, in pairs.
        let rows = crate::library_pages::PAGE + 38;
        let pairs = u128::try_from(rows / 2).expect("pairs");
        let pair = |n: u128| {
            (
                Uuid::from_u128(0xa_0000 + 2 * n),
                Uuid::from_u128(0xa_0001 + 2 * n),
            )
        };
        for n in 0..pairs {
            let (wide, narrow) = pair(n);
            seed(&db, wide, BaseItemKind::Movie, None, 1920).await;
            seed(&db, narrow, BaseItemKind::Movie, None, 640).await;
            for id in [wide, narrow] {
                set_provider_id(&db, id, "Tmdb", &n.to_string()).await;
            }
        }
        let svc = paged_service(&db);

        svc.merge_movies(None).await.expect("merge movies");
        for n in 0..pairs {
            let (wide, narrow) = pair(n);
            assert_eq!(primary_of(&db, &svc, wide).await, None);
            assert_eq!(
                primary_of(&db, &svc, narrow).await.as_deref(),
                Some(guid_to_db(wide).as_str())
            );
        }

        svc.split_movies(None).await.expect("split movies");
        for n in 0..pairs {
            assert_eq!(primary_of(&db, &svc, pair(n).1).await, None);
        }
    }

    /// gl-1013: the episode merge and split read the library a page at a
    /// time too: more episodes than a page, two copies of each number.
    #[tokio::test]
    async fn episode_merge_and_split_read_the_library_a_page_at_a_time() {
        let db = test_db().await;
        // More rows than a page, in pairs.
        let rows = crate::library_pages::PAGE + 38;
        let pairs = u128::try_from(rows / 2).expect("pairs");
        let pair = |n: u128| {
            (
                Uuid::from_u128(0xb_0000 + 2 * n),
                Uuid::from_u128(0xb_0001 + 2 * n),
            )
        };
        for n in 0..pairs {
            let (wide, narrow) = pair(n);
            let number = i64::try_from(n).expect("n") + 1;
            for (id, width) in [(wide, 1920), (narrow, 640)] {
                seed(&db, id, BaseItemKind::Episode, None, width).await;
                set_episode_fields(
                    &db,
                    id,
                    "Show",
                    "Season 1",
                    &format!("Episode {number}"),
                    Some((1, number)),
                    2020,
                )
                .await;
            }
        }
        let svc = paged_service(&db);

        svc.merge_episodes(None).await.expect("merge episodes");
        for n in 0..pairs {
            let (wide, narrow) = pair(n);
            assert_eq!(primary_of(&db, &svc, wide).await, None);
            assert_eq!(
                primary_of(&db, &svc, narrow).await.as_deref(),
                Some(guid_to_db(wide).as_str())
            );
        }

        svc.split_episodes(None).await.expect("split episodes");
        for n in 0..pairs {
            assert_eq!(primary_of(&db, &svc, pair(n).1).await, None);
        }
    }

    #[tokio::test]
    async fn merge_episodes_prefers_provider_ids_over_titles() {
        let db = test_db().await;
        // Same Tvdb id but different titles → still one group. A third
        // episode with a different Tvdb id stays out even with equal titles.
        let a = Uuid::from_u128(0x441);
        let b = Uuid::from_u128(0x442);
        let other = Uuid::from_u128(0x443);
        seed(&db, a, BaseItemKind::Episode, None, 1920).await;
        seed(&db, b, BaseItemKind::Episode, None, 640).await;
        seed(&db, other, BaseItemKind::Episode, None, 640).await;
        set_episode_fields(&db, a, "Show", "Season 1", "Pilot", Some((1, 1)), 2020).await;
        set_episode_fields(
            &db,
            b,
            "Show",
            "Season 1",
            "Pilot (Extended)",
            Some((1, 1)),
            2020,
        )
        .await;
        set_episode_fields(&db, other, "Show", "Season 1", "Pilot", Some((1, 1)), 2020).await;
        set_provider_id(&db, a, "Tvdb", "555").await;
        set_provider_id(&db, b, "Tvdb", "555").await;
        set_provider_id(&db, other, "Tvdb", "556").await;
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());

        svc.merge_episodes(None).await.expect("merge episodes");

        assert_eq!(
            primary_of(&db, &svc, b).await.as_deref(),
            Some(guid_to_db(a).as_str())
        );
        assert_eq!(primary_of(&db, &svc, other).await, None);
    }

    #[tokio::test]
    async fn merge_episodes_groups_by_numbers_without_provider_ids() {
        let db = test_db().await;
        let a = Uuid::from_u128(0x451);
        let b = Uuid::from_u128(0x452);
        let other = Uuid::from_u128(0x453);
        for id in [a, b, other] {
            seed(&db, id, BaseItemKind::Episode, None, 640).await;
        }
        set_episode_fields(&db, a, "Show", "Season 1", "Pilot", Some((1, 1)), 2020).await;
        set_episode_fields(&db, b, "SHOW", "Season 1", "Pilot", Some((1, 1)), 2020).await;
        set_episode_fields(&db, other, "Show", "Season 1", "Pilot", Some((1, 2)), 2020).await;
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());

        svc.merge_episodes(None).await.expect("merge episodes");

        // a+b share `show|number:1:1:` (case-insensitive); `other` differs.
        assert!(
            primary_of(&db, &svc, a).await.is_some() != primary_of(&db, &svc, b).await.is_some(),
            "one of a/b is the primary, the other the alternate"
        );
        assert_eq!(primary_of(&db, &svc, other).await, None);
    }

    /// Sets an episode's stored air date, an RFC 3339 instant
    /// (read-modify-write, as `set_episode_fields`).
    async fn set_premiere_date(db: &Database, id: Uuid, instant: &str) {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let mut item = FerrofinItemRepository::new(db.clone(), lookup)
            .retrieve_item(id)
            .await
            .expect("read")
            .expect("row");
        item.premiere_date = Some(instant.parse().expect("date"));
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[item])
            .await
            .expect("set premiere date");
    }

    // A season of episodes named by air date (`Show - 2023-12-16 - Guest.ts`):
    // no number, no provider id, the series' name and one production year.
    // The airings stay separate episodes, a link an earlier run made between
    // two airings is released, and two copies of one airing still merge, all
    // by the date in the file name. The stored dates are adopted rows: the
    // airings as a London server stores them around the March clock change
    // (local midnight is 00:00Z on Sunday, 23:00Z the day before from Monday
    // on), and the second copy as a server an hour ahead of UTC stores it.
    // Keyed on them, Sunday and Monday would share a day and the two copies
    // would not.
    #[tokio::test]
    async fn merge_episodes_keeps_by_date_airings_apart() {
        let db = test_db().await;
        let (sun, mon, tue) = (
            Uuid::from_u128(0x481),
            Uuid::from_u128(0x482),
            Uuid::from_u128(0x483),
        );
        let (copy_a, copy_b) = (Uuid::from_u128(0x484), Uuid::from_u128(0x485));
        for (id, width, file, stored) in [
            (
                sun,
                1920,
                "Show (1975) - 2024-03-31 06 00 00 - Guest A.ts",
                "2024-03-31T00:00:00Z",
            ),
            (
                mon,
                1920,
                "Show (1975) - 2024-04-01 06 00 00 - Guest B.ts",
                "2024-03-31T23:00:00Z",
            ),
            (
                tue,
                1920,
                "Show (1975) - 2024-04-02 06 00 00 - Guest C.ts",
                "2024-04-01T23:00:00Z",
            ),
            (
                copy_a,
                1920,
                "Show (1975) - 2024-03-24 06 00 00 - Guest D.ts",
                "2024-03-24T00:00:00Z",
            ),
            (
                copy_b,
                640,
                "HD/Show (1975) - 2024-03-24 06 00 00 - Guest D.mkv",
                "2024-03-23T23:00:00Z",
            ),
        ] {
            let path = format!("/tv/Show (1975)/Season 49/{file}");
            seed(&db, id, BaseItemKind::Episode, Some(&path), width).await;
            set_episode_fields(&db, id, "Show", "Season 49", "Show", None, 1975).await;
            set_premiere_date(&db, id, stored).await;
        }
        // What the date-blind key left behind: two airings hidden behind a third.
        let persistence = FerrofinItemPersistenceService::new(db.clone());
        for id in [sun, tue] {
            persistence
                .set_primary_version_id(id, Some(mon))
                .await
                .expect("seed stale link");
        }

        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        svc.merge_episodes(None).await.expect("merge episodes");

        for id in [sun, mon, tue] {
            assert_eq!(primary_of(&db, &svc, id).await, None, "airing {id}");
        }
        assert_eq!(
            primary_of(&db, &svc, copy_b).await,
            Some(guid_to_db(copy_a)),
            "two copies of one airing are one episode"
        );
        assert_eq!(primary_of(&db, &svc, copy_a).await, None);
    }

    // Episodes with no number and no date in their file names reach the title
    // fallback, and the resolver names them all alike when the show's year
    // comes before what tells them apart: `Show (1975) - Guest A.ts` and
    // `Show (1975) - Christmas Special.ts` are both "Show", 1975 (Jellyfin's
    // name for them, and the scan's). They stay apart, and a link an earlier
    // run made between them is released; two copies of one file name in two
    // folders, in any case and container, are still one episode.
    #[tokio::test]
    async fn merge_episodes_keeps_undated_episodes_named_alike_apart() {
        let db = test_db().await;
        let (special, guest_a, guest_b) = (
            Uuid::from_u128(0x491),
            Uuid::from_u128(0x492),
            Uuid::from_u128(0x493),
        );
        let (copy_a, copy_b) = (Uuid::from_u128(0x494), Uuid::from_u128(0x495));
        for (id, width, file) in [
            (special, 1920, "Show (1975) - Christmas Special.ts"),
            (guest_a, 1920, "Show (1975) - Guest A.ts"),
            (guest_b, 1920, "Show (1975) - Guest B.ts"),
            (copy_a, 1920, "Show (1975) - Reunion.ts"),
            (copy_b, 640, "SD/show (1975) - reunion.mkv"),
        ] {
            let path = format!("/tv/Show (1975)/Season 49/{file}");
            seed(&db, id, BaseItemKind::Episode, Some(&path), width).await;
            set_episode_fields(&db, id, "Show", "Season 49", "Show", None, 1975).await;
        }
        let persistence = FerrofinItemPersistenceService::new(db.clone());
        persistence
            .set_primary_version_id(guest_b, Some(guest_a))
            .await
            .expect("seed stale link");

        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        svc.merge_episodes(None).await.expect("merge episodes");

        for id in [special, guest_a, guest_b] {
            assert_eq!(primary_of(&db, &svc, id).await, None, "episode {id}");
        }
        assert_eq!(
            primary_of(&db, &svc, copy_b).await,
            Some(guid_to_db(copy_a)),
            "two copies of one file name are one episode"
        );
        assert_eq!(primary_of(&db, &svc, copy_a).await, None);
    }

    /// Sets the series-row identity the scoped merge key reads.
    async fn set_series_key(db: &Database, id: Uuid, key: &str) {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let mut item = FerrofinItemRepository::new(db.clone(), lookup)
            .retrieve_item(id)
            .await
            .expect("read")
            .expect("row");
        item.series_presentation_unique_key = Some(key.to_owned());
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[item])
            .await
            .expect("save series key");
    }

    // The merge key is scoped to the series ROW: the same show in two
    // libraries (two series rows, one name) must not merge across them, and
    // the bulk task must unlink legacy cross-series links (which the old
    // name-scoped key created) so each library's series regroups internally.
    #[tokio::test]
    async fn merge_episodes_scopes_to_series_row_and_heals_cross_series_links() {
        let db = test_db().await;
        let (hot1, hot2) = (Uuid::from_u128(0x471), Uuid::from_u128(0x472));
        let (cold1, cold2) = (Uuid::from_u128(0x473), Uuid::from_u128(0x474));
        for (id, width) in [(hot1, 1920), (hot2, 640), (cold1, 1920), (cold2, 640)] {
            seed(&db, id, BaseItemKind::Episode, None, width).await;
            set_episode_fields(&db, id, "Show", "Season 1", "Pilot", Some((1, 1)), 2020).await;
        }
        for id in [hot1, hot2] {
            set_series_key(&db, id, "aaaahotseries").await;
        }
        for id in [cold1, cold2] {
            set_series_key(&db, id, "bbbbcoldseries").await;
        }
        // The legacy name-scoped key merged all four across both series.
        let persistence = FerrofinItemPersistenceService::new(db.clone());
        for id in [hot2, cold1, cold2] {
            persistence
                .set_primary_version_id(id, Some(hot1))
                .await
                .expect("seed stale link");
        }

        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());
        svc.merge_episodes(None).await.expect("merge episodes");

        // Hot series: hot2 stays (or is re-linked) under hot1.
        assert_eq!(
            primary_of(&db, &svc, hot2).await,
            Some(guid_to_db(hot1)),
            "same-series link survives"
        );
        assert_eq!(primary_of(&db, &svc, hot1).await, None);
        // Cold series: unlinked from hot1 and regrouped among themselves —
        // the widest (cold1) is primary, cold2 its alternate.
        assert_eq!(
            primary_of(&db, &svc, cold2).await,
            Some(guid_to_db(cold1)),
            "cold pair regroups within its own series"
        );
        assert_eq!(primary_of(&db, &svc, cold1).await, None);
    }

    #[tokio::test]
    async fn excluded_locations_skip_matching_items() {
        let db = test_db().await;
        let inside = Uuid::from_u128(0x461);
        let excluded_a = Uuid::from_u128(0x462);
        let excluded_b = Uuid::from_u128(0x463);
        seed(
            &db,
            inside,
            BaseItemKind::Movie,
            Some("/media/movies/Film/f1.mkv"),
            1920,
        )
        .await;
        seed(
            &db,
            excluded_a,
            BaseItemKind::Movie,
            Some("/media/kids/Film/f2.mkv"),
            640,
        )
        .await;
        seed(
            &db,
            excluded_b,
            BaseItemKind::Movie,
            Some("/media/kids/Film/f3.mkv"),
            480,
        )
        .await;
        for id in [inside, excluded_a, excluded_b] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let plugins = FakePlugins::enabled_with(r#"{"LocationsExcluded":["/media/kids"]}"#);
        let svc = service_over(
            &db,
            plugins,
            vec!["/media/movies".to_owned(), "/media/kids".to_owned()],
        );

        svc.merge_movies(None).await.expect("merge movies");

        // The two duplicates inside the excluded location were never merged
        // (with them filtered out, `inside` has no duplicate left).
        for id in [inside, excluded_a, excluded_b] {
            assert_eq!(primary_of(&db, &svc, id).await, None, "{id}");
        }
    }

    #[tokio::test]
    async fn inactive_library_movies_are_skipped() {
        let db = test_db().await;
        let active = Uuid::from_u128(0x471);
        let inactive = Uuid::from_u128(0x472);
        seed(
            &db,
            active,
            BaseItemKind::Movie,
            Some("/media/movies/Film/f1.mkv"),
            1920,
        )
        .await;
        // Same movie, but its folder lies outside every virtual folder.
        seed(
            &db,
            inactive,
            BaseItemKind::Movie,
            Some("/detached/Film/f2.mkv"),
            640,
        )
        .await;
        for id in [active, inactive] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let svc = service_over(
            &db,
            FakePlugins::enabled(),
            vec!["/media/movies".to_owned()],
        );

        svc.merge_movies(None).await.expect("merge movies");

        // With the inactive copy filtered out there is no duplicate to merge.
        for id in [active, inactive] {
            assert_eq!(primary_of(&db, &svc, id).await, None, "{id}");
        }
    }

    #[tokio::test]
    async fn disabled_plugin_rejects_the_bulk_ops() {
        let db = test_db().await;
        let svc = service_over(&db, FakePlugins::disabled(), Vec::new());
        for result in [
            svc.merge_movies(None).await,
            svc.split_movies(None).await,
            svc.merge_episodes(None).await,
            svc.split_episodes(None).await,
        ] {
            assert!(matches!(result, Err(ServiceError::NotFound(_))));
        }
    }

    #[tokio::test]
    async fn progress_reports_and_reaches_completion() {
        let db = test_db().await;
        let a = Uuid::from_u128(0x481);
        let b = Uuid::from_u128(0x482);
        seed(&db, a, BaseItemKind::Movie, None, 1920).await;
        seed(&db, b, BaseItemKind::Movie, None, 640).await;
        for id in [a, b] {
            set_provider_id(&db, id, "Tmdb", "603").await;
        }
        let svc = service_over(&db, FakePlugins::enabled(), Vec::new());

        let reported = std::sync::Mutex::new(Vec::new());
        let sink = |p: f64| reported.lock().unwrap().push(p);
        svc.merge_movies(Some(&sink)).await.expect("merge");

        let reported = reported.into_inner().unwrap();
        assert!(!reported.is_empty(), "{reported:?}");
        assert_eq!(reported.last().copied(), Some(100.0));
    }

    #[tokio::test]
    async fn tasks_register_the_upstream_pair_and_gate_on_enabled() {
        let db = test_db().await;
        let svc = Arc::new(service_over(&db, FakePlugins::disabled(), Vec::new()));
        let plugins: Arc<dyn PluginManager> = Arc::new(FakePlugins {
            enabled: false,
            config: b"{}".to_vec(),
        });
        let cx = ExtensionContext {
            library: Arc::new(FerrofinLibraryManager::new(
                Arc::new(FerrofinItemRepository::new(
                    db.clone(),
                    Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new()),
                )),
                Arc::new(FerrofinItemCountService::new(db.clone())),
                Arc::new(FerrofinItemPersistenceService::new(db.clone())),
                Arc::new(FerrofinPeopleRepository::new(db.clone())),
            )),
            media_segments: Arc::new(ferrofin_core::FerrofinMediaSegmentManager::new(
                db.clone(),
                Arc::new(FerrofinLibraryManager::new(
                    Arc::new(FerrofinItemRepository::new(
                        db.clone(),
                        Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new()),
                    )),
                    Arc::new(FerrofinItemCountService::new(db.clone())),
                    Arc::new(FerrofinItemPersistenceService::new(db.clone())),
                    Arc::new(FerrofinPeopleRepository::new(db.clone())),
                )),
            )),
            plugins,
            fingerprinter: None,
            ffmpeg: Arc::new(crate::ffmpeg::FakeFfmpeg::default()),
            cache_dir: std::env::temp_dir().into(),
            merge_versions: svc,
            intro_skipper: Arc::new(
                ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore::default(),
            ),
            intro_skipper_runtime: Arc::default(),
            virtual_folders: Arc::new(
                ferrofin_traits::stubs::virtual_folders::DisabledVirtualFolderManager,
            ),
            chapters: Arc::new(crate::tests::NoChapters),
            users: Arc::new(ferrofin_core::FerrofinUserManager::new(db.clone())),
            external_identities: Arc::new(
                ferrofin_core::external_identity_repository::FerrofinExternalIdentityStore::new(
                    db.clone(),
                ),
            ),
            remote_images: Arc::new(
                crate::ldap_auth::provider::profile_image::FakeImages::default(),
            ),
            media_segment_scan: Arc::new(crate::tests::NoScan),
            javascript_injector: Arc::new(
                crate::javascript_injector::JavaScriptInjectorService::new(FakePlugins::disabled()),
            ),
        };

        let tasks = MergeVersionsExtension.tasks(&cx);
        let keys: Vec<&str> = tasks.iter().map(|t| t.key()).collect();
        assert_eq!(keys, ["MergeMoviesTask", "MergeEpisodesTask"]);
        for task in &tasks {
            assert_eq!(task.category(), "Merge Versions");
            let triggers = task.default_triggers();
            assert_eq!(triggers[0].interval_ticks, Some(TICKS_PER_DAY));
            // Daily and ONLY daily, as upstream. A `StartupTrigger` used to sit
            // beside it, compensating for an interval clock that restarted on
            // every boot; the scheduler anchors on the last completion now, so
            // the compensation is gone and merging — which rewrites the library
            // — no longer runs unasked on every boot of an adopted database.
            assert_eq!(
                triggers.len(),
                1,
                "no startup trigger: merging must not run unasked on every boot"
            );
            // Disabled plugin → the task is a silent no-op, not a failure.
            let progress = TaskProgress::default();
            task.execute(&progress).await.expect("skip when disabled");
        }
    }
}
